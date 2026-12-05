//! 传输层服务端 Doom-Loop 检测：请求头注入、SWAR 前置过滤、单趟流式去重与高置信提前中止。

use std::borrow::Cow;
use std::fmt::{self, Formatter};

use serde::de::{
    DeserializeSeed, Deserializer, Error as DeError, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::{Deserialize, Serialize};
use serde_json::Deserializer as JsonDeserializer;

use crate::types::{DoomLoopThreshold, DoomLoopWindowTokens, ExactRepetitionMinTokens};

pub const DOOM_LOOP_CHECK_HEADER: &str = "x-grok-doom-loop-check";
pub const EXACT_REPETITION_CHECK_HEADER: &str = "x-grok-exact-repetition-check";
pub const DOOM_LOOP_CHECK_EVENT_TYPE: &str = "response.doom_loop_check";
pub const THINKING_CHANNEL: &str = "thinking";
pub const MAX_COLLECTED_DOOM_LOOP_SIGNALS: usize = 64;
pub const MAX_DOOM_LOOP_SIGNAL_BYTES: usize = 256;
const DOOM_LOOP_SUBSTRING: &[u8] = b"doom_loop_check";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoomLoopConfig {
    #[serde(default)]
    pub max_threshold: DoomLoopThreshold,
    #[serde(default)]
    pub window_tokens: DoomLoopWindowTokens,
    #[serde(default = "default_exact_min")]
    pub exact_repetition_min_tokens: Option<ExactRepetitionMinTokens>,
    #[serde(default = "default_true")]
    pub inject_headers: bool,
    #[serde(default = "default_true")]
    pub abort_on_confident: bool,
}

fn default_exact_min() -> Option<ExactRepetitionMinTokens> {
    Some(ExactRepetitionMinTokens::default())
}
const fn default_true() -> bool {
    true
}

impl Default for DoomLoopConfig {
    fn default() -> Self {
        Self {
            max_threshold: DoomLoopThreshold::default(),
            window_tokens: DoomLoopWindowTokens::default(),
            exact_repetition_min_tokens: default_exact_min(),
            inject_headers: true,
            abort_on_confident: true,
        }
    }
}

impl DoomLoopConfig {
    #[must_use]
    pub fn is_confident(&self, signal: &DoomLoopSignal) -> bool {
        signal.channel == THINKING_CHANNEL
            && matches!(signal.kind, DoomLoopSignalKind::TailRepetition(t) if t <= self.max_threshold.into_inner())
    }

    #[must_use]
    pub fn confident_triggers(&self, signals: &[DoomLoopSignal]) -> Vec<DoomLoopSignal> {
        signals
            .iter()
            .filter(|s| self.is_confident(s))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DoomLoopSignalKind {
    TailRepetition(u32),
    ExactRepetition {
        sequence_tokens: u32,
        repeat_count: u32,
    },
    LowLogprob,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoomLoopSignal {
    pub kind: DoomLoopSignalKind,
    pub channel: String,
    pub raw: String,
}

fn parse_strict_u32(raw: &str, min: u32) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match raw.parse::<u32>() {
        Ok(val) if val >= min => Some(val),
        Ok(_) => None,
        Err(err) => {
            tracing::trace!(raw, %err, "invalid doom_loop numeric parameter");
            None
        }
    }
}

impl DoomLoopSignal {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let (head, channel) = raw.split_once('@').unwrap_or((raw, ""));
        let kind = match head.split_once(':') {
            Some(("tail_repetition", t)) => parse_strict_u32(t, 2).map_or_else(
                || DoomLoopSignalKind::Unknown(head.to_owned()),
                DoomLoopSignalKind::TailRepetition,
            ),
            Some(("exact_repetition", dims)) => dims
                .split_once('x')
                .and_then(|(s, c)| Some((parse_strict_u32(s, 1)?, parse_strict_u32(c, 1)?)))
                .map_or_else(
                    || DoomLoopSignalKind::Unknown(head.to_owned()),
                    |(sequence_tokens, repeat_count)| DoomLoopSignalKind::ExactRepetition {
                        sequence_tokens,
                        repeat_count,
                    },
                ),
            None if head == "low_logprob" => DoomLoopSignalKind::LowLogprob,
            _ => DoomLoopSignalKind::Unknown(head.to_owned()),
        };
        Self {
            kind,
            channel: channel.to_owned(),
            raw: raw.to_owned(),
        }
    }

    #[must_use]
    pub fn tightest(raws: impl IntoIterator<Item = impl AsRef<str>>) -> Option<String> {
        let (mut first, mut best): (Option<String>, Option<(u32, String)>) = (None, None);
        for raw in raws {
            let raw = raw.as_ref();
            if first.is_none() {
                first = Some(raw.to_owned());
            }
            if let DoomLoopSignalKind::TailRepetition(t) = Self::parse(raw).kind
                && best.as_ref().is_none_or(|(bt, _)| t < *bt)
            {
                best = Some((t, raw.to_owned()));
            }
        }
        best.map(|(_, r)| r).or(first)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoomLoopPeek {
    CheckEvent(Option<Vec<DoomLoopSignal>>),
    ResponseField(Vec<DoomLoopSignal>),
    None,
}

#[inline]
fn contains_doom_loop_check(haystack: &[u8]) -> bool {
    const N: usize = DOOM_LOOP_SUBSTRING.len();
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const K: u64 = 0x6B6B_6B6B_6B6B_6B6B;
    let Some(tail) = haystack.get(N - 1..) else {
        return false;
    };
    let hits = |a: [u8; 8]| -> u64 {
        let x = u64::from_le_bytes(a) ^ K;
        x.wrapping_sub(LO) & !x & HI
    };
    let check = |mut m: u64, base: usize| -> bool {
        while m != 0 {
            let s = base + (m.trailing_zeros() as usize >> 3);
            if haystack.get(s..s + N) == Some(DOOM_LOOP_SUBSTRING) {
                return true;
            }
            m &= m - 1;
        }
        false
    };
    let mut off = 0;
    let (blocks, rem32) = tail.as_chunks::<32>();
    for block in blocks {
        let (w, _) = block.as_chunks::<8>();
        let [w0, w1, w2, w3] = *w else { continue };
        let (h0, h1, h2, h3) = (hits(w0), hits(w1), hits(w2), hits(w3));
        if (h0 | h1 | h2 | h3) != 0
            && (check(h0, off) || check(h1, off + 8) || check(h2, off + 16) || check(h3, off + 24))
        {
            return true;
        }
        off += 32;
    }
    let (words, rem8) = rem32.as_chunks::<8>();
    for &w in words {
        let h = hits(w);
        if h != 0 && check(h, off) {
            return true;
        }
        off += 8;
    }
    rem8.iter()
        .enumerate()
        .any(|(i, &b)| b == b'k' && haystack.get(off + i..off + i + N) == Some(DOOM_LOOP_SUBSTRING))
}

trait LenientDefault<'de> {
    type Out;
    fn fallback(&self) -> Self::Out;
}

macro_rules! impl_lenient_seed {
    ($de:lifetime, $ty:ty, $($body:tt)*) => {
        impl<$de> DeserializeSeed<$de> for $ty {
            type Value = <Self as LenientDefault<$de>>::Out;
            fn deserialize<D: Deserializer<$de>>(self, d: D) -> Result<Self::Value, D::Error> { d.deserialize_any(self) }
        }
        impl<$de> Visitor<$de> for $ty {
            type Value = <Self as LenientDefault<$de>>::Out;
            fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result { f.write_str("any JSON value") }
            fn visit_bool<E: DeError>(self, _: bool) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_i64<E: DeError>(self, _: i64) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_u64<E: DeError>(self, _: u64) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_f64<E: DeError>(self, _: f64) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_unit<E: DeError>(self) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_none<E: DeError>(self) -> Result<Self::Value, E> { Ok(self.fallback()) }
            fn visit_some<D: Deserializer<$de>>(self, d: D) -> Result<Self::Value, D::Error> { d.deserialize_any(self) }
            $($body)*
        }
    };
}

struct LenientStr;
impl<'de> LenientDefault<'de> for LenientStr {
    type Out = Option<Cow<'de, str>>;
    fn fallback(&self) -> Self::Out {
        None
    }
}
impl_lenient_seed!('de, LenientStr,
    fn visit_borrowed_str<E: DeError>(self, v: &'de str) -> Result<Self::Value, E> { Ok(Some(Cow::Borrowed(v))) }
    fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> { Ok(Some(Cow::Owned(v.to_owned()))) }
    fn visit_string<E: DeError>(self, v: String) -> Result<Self::Value, E> { Ok(Some(Cow::Owned(v))) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Self::Value, A::Error> { while s.next_element::<IgnoredAny>()?.is_some() {} Ok(None) }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> { while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {} Ok(None) }
);

struct TriggersSeed<'a>(Option<&'a DoomLoopConfig>);
impl<'de> LenientDefault<'de> for TriggersSeed<'_> {
    type Out = Option<Vec<DoomLoopSignal>>;
    fn fallback(&self) -> Self::Out {
        None
    }
}
impl_lenient_seed!('de, TriggersSeed<'_>,
    fn visit_str<E: DeError>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> { while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {} Ok(None) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let (mut out, mut normal, mut confident) = (Vec::new(), 0usize, 0usize);
        while let Some(opt_raw) = seq.next_element_seed(LenientStr)? {
            let Some(raw) = opt_raw else { continue };
            let Some(cfg) = self.0 else { out.push(DoomLoopSignal::parse(&raw)); continue };
            if raw.len() > MAX_DOOM_LOOP_SIGNAL_BYTES || out.iter().any(|s: &DoomLoopSignal| s.raw == raw.as_ref()) { continue; }
            let sig = DoomLoopSignal::parse(&raw);
            if cfg.abort_on_confident && cfg.is_confident(&sig) {
                if confident < MAX_COLLECTED_DOOM_LOOP_SIGNALS { confident += 1; out.push(sig); }
            } else if normal + confident < MAX_COLLECTED_DOOM_LOOP_SIGNALS {
                normal += 1;
                out.push(sig);
            }
            if normal + confident >= MAX_COLLECTED_DOOM_LOOP_SIGNALS && (!cfg.abort_on_confident || confident >= MAX_COLLECTED_DOOM_LOOP_SIGNALS) {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                break;
            }
        }
        Ok(Some(out))
    }
);

#[derive(Clone, Copy)]
struct CheckSeed<'a> {
    config: Option<&'a DoomLoopConfig>,
    nested_response: bool,
}
impl<'de> LenientDefault<'de> for CheckSeed<'_> {
    type Out = Option<Vec<DoomLoopSignal>>;
    fn fallback(&self) -> Self::Out {
        None
    }
}
impl_lenient_seed!('de, CheckSeed<'_>,
    fn visit_str<E: DeError>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Self::Value, A::Error> { while s.next_element::<IgnoredAny>()?.is_some() {} Ok(None) }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let target = if self.nested_response { "doom_loop_check" } else { "triggers" };
        let mut triggers = None;
        while let Some(key) = map.next_key_seed(LenientStr)? {
            if key.as_deref() == Some(target) {
                triggers = if self.nested_response {
                    map.next_value_seed(CheckSeed { config: self.config, nested_response: false })?
                } else {
                    map.next_value_seed(TriggersSeed(self.config))?
                };
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        Ok(triggers)
    }
);

struct EnvelopeSeed<'a> {
    config: Option<&'a DoomLoopConfig>,
    named_check: bool,
}
impl EnvelopeSeed<'_> {
    fn empty_peek(&self) -> DoomLoopPeek {
        if self.named_check {
            DoomLoopPeek::CheckEvent(None)
        } else {
            DoomLoopPeek::None
        }
    }
}
impl<'de> LenientDefault<'de> for EnvelopeSeed<'_> {
    type Out = DoomLoopPeek;
    fn fallback(&self) -> Self::Out {
        self.empty_peek()
    }
}
impl_lenient_seed!('de, EnvelopeSeed<'_>,
    fn visit_str<E: DeError>(self, _: &str) -> Result<Self::Value, E> { Ok(self.empty_peek()) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Self::Value, A::Error> { while s.next_element::<IgnoredAny>()?.is_some() {} Ok(self.empty_peek()) }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut event_type, mut top, mut resp) = (None, None, None);
        while let Some(key) = map.next_key_seed(LenientStr)? {
            match key.as_deref() {
                Some("type") => event_type = map.next_value_seed(LenientStr)?,
                Some("doom_loop_check") => top = map.next_value_seed(CheckSeed { config: self.config, nested_response: false })?,
                Some("response") if !self.named_check => resp = map.next_value_seed(CheckSeed { config: self.config, nested_response: true })?,
                _ => { let _: IgnoredAny = map.next_value()?; }
            }
        }
        Ok(if self.named_check || event_type.as_deref() == Some(DOOM_LOOP_CHECK_EVENT_TYPE) {
            DoomLoopPeek::CheckEvent(top)
        } else if let Some(signals) = resp {
            DoomLoopPeek::ResponseField(signals)
        } else {
            DoomLoopPeek::None
        })
    }
);

fn parse_envelope(data: &[u8], config: Option<&DoomLoopConfig>, named_check: bool) -> DoomLoopPeek {
    let mut de = JsonDeserializer::from_slice(data);
    let seed = EnvelopeSeed {
        config,
        named_check,
    };
    let fallback = seed.empty_peek();
    match seed
        .deserialize(&mut de)
        .and_then(|peek| de.end().map(|()| peek))
    {
        Ok(peek) => peek,
        Err(err) => {
            tracing::trace!(%err, "doom_loop_check payload is not valid JSON");
            fallback
        }
    }
}

#[must_use]
pub fn peek_doom_loop(data: &str) -> DoomLoopPeek {
    peek_doom_loop_bytes(data.as_bytes())
}
#[must_use]
pub fn peek_doom_loop_bytes(data: &[u8]) -> DoomLoopPeek {
    if !contains_doom_loop_check(data) {
        return DoomLoopPeek::None;
    }
    parse_envelope(data, None, false)
}

#[derive(Debug, Default)]
pub struct DoomLoopInspection {
    pub swallow_frame: bool,
    pub new_signals: Vec<DoomLoopSignal>,
    pub abort_triggers: Option<Vec<DoomLoopSignal>>,
}

#[derive(Debug)]
pub struct DoomLoopDetector {
    config: DoomLoopConfig,
    collected: Vec<DoomLoopSignal>,
    malformed_logged: bool,
}

impl DoomLoopDetector {
    #[must_use]
    pub fn new(config: DoomLoopConfig) -> Self {
        Self {
            config,
            collected: Vec::new(),
            malformed_logged: false,
        }
    }

    #[must_use]
    pub fn request_headers(&self) -> Vec<(&'static str, String)> {
        if !self.config.inject_headers {
            return Vec::new();
        }
        let mut h = vec![(
            DOOM_LOOP_CHECK_HEADER,
            self.config.window_tokens.into_inner().to_string(),
        )];
        if let Some(min) = self.config.exact_repetition_min_tokens {
            h.push((EXACT_REPETITION_CHECK_HEADER, min.into_inner().to_string()));
        }
        h
    }

    pub fn inspect(&mut self, event_name: &str, data: &str) -> DoomLoopInspection {
        self.inspect_bytes(event_name, data.as_bytes())
    }

    pub fn inspect_bytes(&mut self, event_name: &str, data: &[u8]) -> DoomLoopInspection {
        let named = event_name == DOOM_LOOP_CHECK_EVENT_TYPE;
        if !named && !contains_doom_loop_check(data) {
            return DoomLoopInspection::default();
        }
        let (signals, swallow) = match parse_envelope(data, Some(&self.config), named) {
            DoomLoopPeek::CheckEvent(Some(s)) => (s, true),
            DoomLoopPeek::CheckEvent(None) => {
                self.log_malformed_once();
                return DoomLoopInspection {
                    swallow_frame: true,
                    ..Default::default()
                };
            }
            DoomLoopPeek::ResponseField(s) => (s, false),
            DoomLoopPeek::None => return DoomLoopInspection::default(),
        };
        let (mut new_signals, mut frame_confident) = (Vec::new(), Vec::new());
        if signals.is_empty() {
            self.log_malformed_once();
        } else {
            for sig in signals {
                if self.config.abort_on_confident
                    && frame_confident.len() < MAX_COLLECTED_DOOM_LOOP_SIGNALS
                    && self.config.is_confident(&sig)
                {
                    frame_confident.push(sig.clone());
                }
                if self.collected.len() < MAX_COLLECTED_DOOM_LOOP_SIGNALS
                    && !self.collected.iter().any(|s| s.raw == sig.raw)
                {
                    new_signals.push(sig.clone());
                    self.collected.push(sig);
                }
            }
        }
        let abort_triggers = if self.config.abort_on_confident
            && (!frame_confident.is_empty()
                || self.collected.iter().any(|s| self.config.is_confident(s)))
        {
            let mut confident = self.config.confident_triggers(&self.collected);
            for sig in frame_confident {
                if confident.len() >= MAX_COLLECTED_DOOM_LOOP_SIGNALS {
                    break;
                }
                if !confident.iter().any(|s| s.raw == sig.raw) {
                    confident.push(sig);
                }
            }
            (!confident.is_empty()).then_some(confident)
        } else {
            None
        };
        DoomLoopInspection {
            swallow_frame: swallow || named,
            new_signals,
            abort_triggers,
        }
    }

    #[must_use]
    pub fn signals(&self) -> &[DoomLoopSignal] {
        &self.collected
    }
    #[must_use]
    pub fn into_signals(self) -> Vec<DoomLoopSignal> {
        self.collected
    }

    fn log_malformed_once(&mut self) {
        if !self.malformed_logged {
            self.malformed_logged = true;
            tracing::debug!("doom-loop check payload malformed or empty; ignoring");
        }
    }
}
