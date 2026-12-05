//! `HookChain` 同步优先零分配调度引擎与异步续跑桥接。

use std::any::Any;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use aelita_events::Observation;
use aelita_types::id::{HookName, TurnIndex};
use futures::FutureExt;
use futures::future::BoxFuture;
use smallvec::SmallVec;

use super::{FailureHandling, HookChain, HookEntry, handle_entry_error_fields};
use crate::error::HookError;
use crate::hook::{AgentLoopHook, HookFuture};
use crate::stop_guard::StopGuard;
use crate::types::{CoreHookPoint, HookEntryConfig, HookFailureRecord, HookHealth, HookPointSet};

#[derive(Default)]
pub(super) struct SysMsgBuf {
    first: Option<Arc<str>>,
    buf: Option<String>,
}

impl SysMsgBuf {
    #[inline]
    pub(super) fn push(&mut self, next: Option<Arc<str>>) {
        self.push_sep(next, "\n");
    }
    #[inline]
    pub(super) fn push_sep(&mut self, next: Option<Arc<str>>, sep: &str) {
        let Some(msg) = next else { return };
        if msg.is_empty() {
            return;
        }
        if let Some(buf) = self.buf.as_mut() {
            buf.push_str(sep);
            buf.push_str(&msg);
        } else if let Some(first) = self.first.take() {
            let mut s = String::with_capacity(
                first
                    .len()
                    .saturating_add(sep.len())
                    .saturating_add(msg.len()),
            );
            s.push_str(&first);
            s.push_str(sep);
            s.push_str(&msg);
            self.buf = Some(s);
        } else {
            self.first = Some(msg);
        }
    }
    #[inline]
    pub(super) fn finish(self) -> Option<Arc<str>> {
        match self.buf {
            Some(s) => Some(Arc::from(s)),
            None => self.first,
        }
    }
}

pub(super) enum FoldStep {
    Continue,
    Break,
}
pub(super) enum StepInput<R> {
    Ok(R, HookHealth, HookEntryConfig),
    Block(Arc<str>, HookError),
}

pub(super) struct DispatchCall<'a, Ctx, Raw> {
    pub(super) point: CoreHookPoint,
    pub(super) turn: Option<TurnIndex>,
    pub(super) ctx: Ctx,
    pub(super) call: fn(&'a mut dyn AgentLoopHook, Ctx) -> HookFuture<'a, Raw>,
}
struct SendHookPtr<'a> {
    ptr: *mut (dyn AgentLoopHook + 'a),
    _marker: PhantomData<&'a mut (dyn AgentLoopHook + 'a)>,
}
// SAFETY: `AgentLoopHook: Send`; `SendHookPtr<'a>` holds exclusive `'a` access
// derived from `&'a mut dyn AgentLoopHook` and is only read after its sibling `BoxFuture` drops.
unsafe impl Send for SendHookPtr<'_> {}
impl SendHookPtr<'_> {
    /// SAFETY: Caller must have dropped any `BoxFuture` borrowing `*self.ptr`.
    unsafe fn health(self) -> HookHealth {
        // SAFETY: The exclusive borrow held by the completed `BoxFuture` has ended.
        unsafe { (&*self.ptr).health() }
    }
}
pub(super) struct PendingHookCall<'a, T> {
    fut: BoxFuture<'a, Result<T, HookError>>,
    hook: SendHookPtr<'a>,
}
impl<T> PendingHookCall<'_, T> {
    pub(super) async fn await_with_health(self) -> Result<(T, HookHealth), HookError> {
        let Self { fut, hook } = self;
        let val = await_guarded_pending(fut).await?;
        // SAFETY: `await_guarded_pending` took `fut` by value and dropped it before returning.
        let health = unsafe { hook.health() };
        Ok((val, health))
    }
}
pub(super) enum SyncOrPending<'a, T> {
    Ready(Result<(T, HookHealth), HookError>),
    Pending(PendingHookCall<'a, T>),
}

pub(super) fn invoke_hook_step<'a, Ctx, T>(
    hook: &'a mut (dyn AgentLoopHook + 'a),
    ctx: Ctx,
    call: fn(&'a mut (dyn AgentLoopHook + 'a), Ctx) -> HookFuture<'a, T>,
) -> SyncOrPending<'a, T> {
    let ptr: *mut (dyn AgentLoopHook + 'a) = hook;
    let step = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `ptr` is uniquely derived from `hook` and exclusively borrowed by `call` until `Ready` or `fut` drops.
        unsafe { call(&mut *ptr, ctx) }
    }));
    match step {
        Ok(HookFuture::Ready(Some(Ok(val)))) => {
            // SAFETY: `HookFuture::Ready` holds no borrow of `*ptr`.
            let health = unsafe { (&*ptr).health() };
            SyncOrPending::Ready(Ok((val, health)))
        }
        Ok(HookFuture::Ready(Some(Err(err)))) => SyncOrPending::Ready(Err(err)),
        Ok(HookFuture::Ready(None)) => SyncOrPending::Ready(Err(HookError::ExecutionFailed {
            detail: Arc::from("HookFuture returned empty Ready slot"),
        })),
        Ok(HookFuture::Pending(fut)) => SyncOrPending::Pending(PendingHookCall {
            fut,
            hook: SendHookPtr {
                ptr,
                _marker: PhantomData,
            },
        }),
        Err(payload) => SyncOrPending::Ready(Err(HookError::Panicked {
            detail: panic_payload_to_arc(payload),
        })),
    }
}

async fn await_guarded_pending<T>(
    fut: BoxFuture<'_, Result<T, HookError>>,
) -> Result<T, HookError> {
    match AssertUnwindSafe(fut).catch_unwind().await {
        Ok(res) => res,
        Err(payload) => Err(HookError::Panicked {
            detail: panic_payload_to_arc(payload),
        }),
    }
}
fn panic_payload_to_arc(payload: Box<dyn Any + Send>) -> Arc<str> {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        Arc::from(*msg)
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        Arc::from(msg.as_str())
    } else {
        Arc::from("non-string panic payload")
    }
}
#[inline]
fn take_entry_at(
    slice: &mut [HookEntry],
    rel: usize,
) -> Option<(&mut HookEntry, &mut [HookEntry])> {
    slice.split_at_mut_checked(rel)?.1.split_first_mut()
}
pub(super) struct EntryCursor<'a> {
    slice: &'a mut [HookEntry],
    base: usize,
    indices: &'a [u16],
}
impl<'a> EntryCursor<'a> {
    #[inline]
    pub(super) const fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }
    #[inline]
    pub(super) fn pop(self) -> Option<(&'a mut HookEntry, u16, Self)> {
        let Self {
            mut slice,
            mut base,
            mut indices,
        } = self;
        while let Some((&raw_idx, next)) = indices.split_first() {
            let idx = usize::from(raw_idx);
            let (entry, rest) = take_entry_at(slice, idx.checked_sub(base)?)?;
            slice = rest;
            base = idx.saturating_add(1);
            indices = next;
            if !entry.consumed {
                return Some((
                    entry,
                    raw_idx,
                    Self {
                        slice,
                        base,
                        indices,
                    },
                ));
            }
        }
        None
    }
}
pub(super) struct PendingEntry<'a, T> {
    pub(super) call: PendingHookCall<'a, T>,
    pub(super) name: &'a HookName,
    pub(super) cfg: HookEntryConfig,
    pub(super) consumed: &'a mut bool,
    pub(super) idx: u16,
}

pub(super) struct DispatchState<'a> {
    all_index: &'a [SmallVec<[u16; 4]>; 26],
    failures: &'a mut Vec<HookFailureRecord>,
    observation: Option<&'a Observation>,
    subscribed_mask: &'a mut HookPointSet,
    needs_purge: &'a mut bool,
    stop_guard: &'a mut StopGuard,
    consumed_indices: SmallVec<[u16; 4]>,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    fatal_err: Option<HookError>,
}

impl DispatchState<'_> {
    pub(super) fn apply<Raw, S, Step>(
        &mut self,
        res: Result<(Raw, HookHealth), HookError>,
        acc: &mut S,
        step: &mut Step,
        (name, cfg, consumed, raw_idx): (&HookName, HookEntryConfig, &mut bool, u16),
    ) -> bool
    where
        Step: FnMut(&mut S, StepInput<Raw>) -> Result<FoldStep, HookError>,
    {
        let err = match res {
            Ok((raw, health)) => match step(acc, StepInput::Ok(raw, health, cfg)) {
                Ok(flow) => {
                    if cfg.once && health == HookHealth::Healthy {
                        *consumed = true;
                        self.consumed_indices.push(raw_idx);
                    }
                    return matches!(flow, FoldStep::Continue);
                }
                Err(validation_err) => validation_err,
            },
            Err(exec_err) => exec_err,
        };
        match handle_entry_error_fields(
            self.failures,
            self.observation,
            name,
            cfg,
            self.point,
            self.turn,
            err,
        ) {
            FailureHandling::PropagateFatal(fatal) => {
                self.fatal_err = Some(fatal);
                false
            }
            FailureHandling::Block { reason, err } => {
                match step(acc, StepInput::Block(reason, err)) {
                    Ok(flow) => matches!(flow, FoldStep::Continue),
                    Err(fatal) => {
                        self.fatal_err = Some(fatal);
                        false
                    }
                }
            }
            FailureHandling::Continue => true,
        }
    }

    pub(super) fn finalize<S, Out, Fin>(self, acc: S, finish: Fin) -> Result<Out, HookError>
    where
        Fin: FnOnce(S, &mut StopGuard) -> Result<Out, HookError>,
    {
        if !self.consumed_indices.is_empty() {
            let mut new_mask = HookPointSet::EMPTY;
            for p in CoreHookPoint::ALL {
                if let Some(subs) = self.all_index.get(p as usize)
                    && subs.iter().any(|i| !self.consumed_indices.contains(i))
                {
                    new_mask = new_mask.with(p);
                }
            }
            *self.subscribed_mask = new_mask;
            *self.needs_purge = true;
        }
        if let Some(err) = self.fatal_err {
            return Err(err);
        }
        finish(acc, self.stop_guard)
    }
}

pub(super) fn prepare_dispatch<'a>(
    chain: &'a mut HookChain,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
) -> Result<(EntryCursor<'a>, DispatchState<'a>), &'a mut StopGuard> {
    if chain.needs_purge {
        chain.purge_consumed();
    }
    let Some(all_index) = chain.point_index.as_deref() else {
        return Err(&mut chain.stop_guard);
    };
    let Some(indices) = all_index.get(point as usize).map(SmallVec::as_slice) else {
        return Err(&mut chain.stop_guard);
    };
    if indices.is_empty() {
        return Err(&mut chain.stop_guard);
    }
    Ok((
        EntryCursor {
            slice: chain.entries.as_mut_slice(),
            base: 0,
            indices,
        },
        DispatchState {
            all_index,
            failures: &mut chain.failures,
            observation: chain.observation.as_ref(),
            subscribed_mask: &mut chain.subscribed_mask,
            needs_purge: &mut chain.needs_purge,
            stop_guard: &mut chain.stop_guard,
            consumed_indices: SmallVec::new(),
            point,
            turn,
            fatal_err: None,
        },
    ))
}

pub(super) fn dispatch_point<
    'a,
    Ctx: Copy + Send + 'a,
    Raw: Send + 'static,
    Out: Send + 'static,
    S: Send + 'a,
    Step,
    Fin,
>(
    chain: &'a mut HookChain,
    spec: DispatchCall<'a, Ctx, Raw>,
    mut acc: S,
    mut step: Step,
    finish: Fin,
) -> HookFuture<'a, Out>
where
    Step: FnMut(&mut S, StepInput<Raw>) -> Result<FoldStep, HookError> + Send + 'a,
    Fin: FnOnce(S, &mut StopGuard) -> Result<Out, HookError> + Send + 'a,
{
    let (mut cursor, mut state) = match prepare_dispatch(chain, spec.point, spec.turn) {
        Ok(parts) => parts,
        Err(sg) => return HookFuture::ready(finish(acc, sg)),
    };
    while let Some((
        HookEntry {
            name,
            config,
            hook,
            consumed,
        },
        raw_idx,
        next,
    )) = cursor.pop()
    {
        cursor = next;
        let cfg = *config;
        match invoke_hook_step(&mut **hook, spec.ctx, spec.call) {
            SyncOrPending::Ready(res) => {
                if !state.apply(res, &mut acc, &mut step, (name, cfg, consumed, raw_idx)) {
                    break;
                }
            }
            SyncOrPending::Pending(call) => {
                let first = PendingEntry {
                    call,
                    name,
                    cfg,
                    consumed,
                    idx: raw_idx,
                };
                return HookFuture::pending(finish_point_pending(
                    first,
                    cursor,
                    state,
                    spec,
                    acc,
                    (step, finish),
                ));
            }
        }
    }
    HookFuture::ready(state.finalize(acc, finish))
}

async fn finish_point_pending<
    'a,
    Ctx: Copy + Send + 'a,
    Raw: Send + 'static,
    Out: Send + 'static,
    S: Send + 'a,
    Step,
    Fin,
>(
    first: PendingEntry<'a, Raw>,
    mut cursor: EntryCursor<'a>,
    mut state: DispatchState<'a>,
    spec: DispatchCall<'a, Ctx, Raw>,
    mut acc: S,
    (mut step, finish): (Step, Fin),
) -> Result<Out, HookError>
where
    Step: FnMut(&mut S, StepInput<Raw>) -> Result<FoldStep, HookError> + Send + 'a,
    Fin: FnOnce(S, &mut StopGuard) -> Result<Out, HookError> + Send + 'a,
{
    let res = first.call.await_with_health().await;
    let mut keep = state.apply(
        res,
        &mut acc,
        &mut step,
        (first.name, first.cfg, first.consumed, first.idx),
    );
    while keep {
        let Some((
            HookEntry {
                name,
                config,
                hook,
                consumed,
            },
            raw_idx,
            next,
        )) = cursor.pop()
        else {
            break;
        };
        cursor = next;
        let res = match invoke_hook_step(&mut **hook, spec.ctx, spec.call) {
            SyncOrPending::Ready(r) => r,
            SyncOrPending::Pending(p) => p.await_with_health().await,
        };
        keep = state.apply(res, &mut acc, &mut step, (name, *config, consumed, raw_idx));
    }
    state.finalize(acc, finish)
}

macro_rules! dispatch_abort {
    ($chain:expr, $point:ident, $turn:expr, $ctx:expr, $method:ident, $out:ident, $act:ident, $ok:ident, $stop:ident, $san:ident $(, vec $vf:ident, $blk:ident)?) => {
        dispatch_point(
            $chain, DispatchCall { point: CoreHookPoint::$point, turn: $turn, ctx: $ctx, call: |h, c| h.$method(c) },
            dispatch_abort!(@init $act::$ok $(, $vf)?),
            |acc, ev| match ev {
                StepInput::Ok(raw, health, _) => {
                    let o = sanitize::$san(raw, health);
                    dispatch_abort!(@sys acc $(, $vf)?).push(o.system_message);
                    match o.action {
                        $act::$stop { reason } => { acc.0 = $act::$stop { reason: cap_denial_reason(reason) }; dispatch_abort!(@clr acc $(, $vf)?); Ok(FoldStep::Break) }
                        $act::$ok => { $( if !o.$vf.is_empty() { acc.1.extend(o.$vf); } )? Ok(FoldStep::Continue) }
                    }
                }
                StepInput::Block(reason, _) => dispatch_abort!(@blk $( $blk, $vf, )? acc, reason, $act, $stop),
            },
            |acc, _| Ok($out { action: acc.0, $( $vf: acc.1, )? system_message: dispatch_abort!(@fin acc $(, $vf)?).finish() }),
        )
    };
    (@init $ok:expr, $v:ident) => { ($ok, SmallVec::<[HookContextInjection; 1]>::new(), SysMsgBuf::default()) };
    (@init $ok:expr) => { ($ok, SysMsgBuf::default()) };
    (@sys $a:ident, $v:ident) => { &mut $a.2 }; (@sys $a:ident) => { &mut $a.1 };
    (@fin $a:ident, $v:ident) => { $a.2 }; (@fin $a:ident) => { $a.1 };
    (@clr $a:ident, $v:ident) => { $a.1.clear() }; (@clr $a:ident) => {};
    (@blk non_blockable, $v:ident, $a:ident, $r:ident, $act:ident, $s:ident) => {{ drop($r); Ok(FoldStep::Continue) }};
    (@blk blockable, $v:ident, $a:ident, $r:ident, $act:ident, $s:ident) => {{ $a.0 = $act::$s { reason: $r }; $a.1.clear(); Ok(FoldStep::Break) }};
    (@blk $a:ident, $r:ident, $act:ident, $s:ident) => {{ $a.0 = $act::$s { reason: $r }; Ok(FoldStep::Break) }};
}
