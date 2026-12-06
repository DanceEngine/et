//! Super-crazy-user 100%-feature black-box test suite for `aelita-session` & `aelita-agent-loop`.
//! Strictly zero-mock: uses real `SamplerActor`, real live LLM endpoints from `.env`,
//! real filesystem storage, real `ToolRegistry` / `DefaultToolRuntime`, real `PermissionEngine`,
//! real `HookChain`, and real `V1CompactionStrategy`.

mod chaos_proxy;
mod group_a_lifecycle_storage;
mod group_b_mail_queue_chaos;
mod group_c_protocols_inference;
mod group_d_tools_deferred;
mod group_e_permissions;
mod group_f_hooks;
mod group_g_compaction;
mod group_h_control_fork_deadlock_usage;
mod group_i_deep_session_bugs;
mod group_j_control_and_hook_traps;
mod group_k_edge_cases_and_accounting;
mod group_l_ultra_chaos;
mod group_m_security_bypasses;
mod group_n_lifecycle_poison_and_crash_chaos;
mod group_o_hooks_chaos;
mod group_p_prompt_queue_and_scheduling_chaos;
mod group_q_compaction_apocalypse;
mod group_r_tools_and_search_chaos;
mod group_s_wire_protocol_and_sampler_chaos;
mod group_t_apocalyptic_fuzz_and_concurrency_torture;
mod harness;
