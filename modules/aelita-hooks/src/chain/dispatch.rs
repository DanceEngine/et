//! `HookChain` 内部统一条目循环宏：零重复收口订阅过滤、同步/异步 panic 隔离、故障分级处置与 `once` 清理。

macro_rules! for_each_hook_entry {
    (
        $self:ident,
        $point:expr,
        $turn:expr,
        $entry:ident => $invoke:expr,
        on_ok($raw:ident, $health:ident) => $ok_body:block,
        on_block($reason:ident, $err:ident) => $block_body:block
    ) => {{
        let mut fatal_err: Option<$crate::error::HookError> = None;
        for $entry in &mut $self.entries {
            if !$crate::chain::entry_matches($entry, $point) {
                continue;
            }
            match $crate::chain::invoke_guarded(|| $invoke).await {
                Ok($raw) => {
                    let $health = $entry.hook.health();
                    $ok_body
                }
                Err(err) => match $crate::chain::handle_entry_error(
                    &mut $self.failures,
                    $self.observation.as_ref(),
                    $entry,
                    $point,
                    $turn,
                    err,
                ) {
                    $crate::chain::FailureHandling::PropagateFatal(fatal) => {
                        fatal_err = Some(fatal);
                        break;
                    }
                    $crate::chain::FailureHandling::Block {
                        reason: $reason,
                        err: $err,
                    } => $block_body,
                    $crate::chain::FailureHandling::Continue => {}
                },
            }
        }
        $self.purge_consumed();
        if let Some(err) = fatal_err {
            return Err(err);
        }
    }};
}
