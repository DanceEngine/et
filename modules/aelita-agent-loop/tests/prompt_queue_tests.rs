use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::prompt_queue::{
    DropReason, FollowUpMode, PendingPrompt, PromptPendingQueue, QueueRecord, QueueRecordDropped,
    QueueRecordKind, apply_record, claim_by_id, claim_follow_up, claim_steering, drain_and_reduce,
    prompt_queue, recv_and_reduce,
};
use aelita_types::basic_types::{Image, ImageDetail};
use aelita_types::id::{MediaUrl, PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use serde_json::json;
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;

type TestResult = Result<(), Box<dyn Error>>;

fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms)
}

fn user_prompt(id: PromptId, at: i64, delivery: Delivery, text: &str) -> Prompt {
    Prompt {
        id,
        source: PromptSource::User,
        delivery,
        created_at: ts(at),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

fn system_prompt(id: PromptId, at: i64, delivery: Delivery, text: &str) -> Prompt {
    Prompt::system_injection_text(id, ts(at), delivery, text)
}

#[test]
fn steering_fifo_preserves_follow_up_and_multimodal_content() -> TestResult {
    let (tx, mut rx) = prompt_queue();
    let mut queue = PromptPendingQueue::default();

    let id_s1 = PromptId::now_v7();
    let id_f1 = PromptId::now_v7();
    let id_s2 = PromptId::now_v7();
    let id_sys = PromptId::now_v7();

    let mut multimodal = user_prompt(id_s2, 102, Delivery::Steering, "look at image");
    multimodal.content.push(PromptContent::Image(
        Image::from_url(
            MediaUrl::try_new(Arc::<str>::from("https://example.com/a.png"))?,
            None,
        )
        .with_detail(ImageDetail::High),
    ));

    tx.send(QueueRecord::Push {
        prompt: user_prompt(id_s1, 100, Delivery::Steering, "s1"),
        follow_up: FollowUpMode::Single,
    })?;
    tx.send(QueueRecord::Push {
        prompt: user_prompt(id_f1, 101, Delivery::FollowUp, "f1"),
        follow_up: FollowUpMode::Single,
    })?;
    tx.send(QueueRecord::Push {
        prompt: multimodal.clone(),
        follow_up: FollowUpMode::Single,
    })?;
    tx.send(QueueRecord::Push {
        prompt: system_prompt(id_sys, 103, Delivery::Steering, "sys"),
        follow_up: FollowUpMode::Single,
    })?;

    let drops = drain_and_reduce(&mut rx, &mut queue);
    assert!(drops.is_empty());
    assert_eq!(queue.pending.len(), 4);

    let claimed = claim_steering(&mut queue);
    let claimed_ids: Vec<PromptId> = claimed.iter().map(|p| p.id).collect();
    assert_eq!(claimed_ids, vec![id_s1, id_s2, id_sys]);
    assert_eq!(claimed.get(1), Some(&multimodal));

    assert!(queue.consumed.contains(&id_s1));
    assert!(queue.consumed.contains(&id_s2));
    assert!(queue.consumed.contains(&id_sys));
    assert!(!queue.consumed.contains(&id_f1));

    assert_eq!(queue.pending.len(), 1);
    assert_eq!(queue.pending.first().map(|e| e.prompt.id), Some(id_f1));
    Ok(())
}

#[test]
fn duplicate_push_and_already_consumed_drops() {
    let mut queue = PromptPendingQueue::default();
    let id = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id, 100, Delivery::Steering, "v1"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id, 200, Delivery::Steering, "dup"),
                follow_up: FollowUpMode::Merge,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Push,
            reason: DropReason::DuplicatePush,
        })
    );
    assert_eq!(
        queue.pending.first().map(|e| e.prompt.text_content()),
        Some("v1".to_owned())
    );
    assert_eq!(queue.pending.first().map(|e| e.latest), Some(ts(100)));

    let claimed = claim_steering(&mut queue);
    assert_eq!(claimed.len(), 1);
    assert!(queue.pending.is_empty());
    assert!(queue.consumed.contains(&id));

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id, 300, Delivery::Steering, "resend"),
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Push,
            reason: DropReason::AlreadyConsumed,
        })
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(id, 301, Delivery::Steering, "late replace"),
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Replace,
            reason: DropReason::AlreadyConsumed,
        })
    );
    assert_eq!(
        apply_record(&mut queue, QueueRecord::Remove { id, at: ts(302) }),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Remove,
            reason: DropReason::AlreadyConsumed,
        })
    );
    assert_eq!(
        apply_record(&mut queue, QueueRecord::Hold { id, at: ts(303) }),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Hold,
            reason: DropReason::AlreadyConsumed,
        })
    );
    assert_eq!(
        apply_record(&mut queue, QueueRecord::Unhold { id, at: ts(304) }),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Unhold,
            reason: DropReason::AlreadyConsumed,
        })
    );
    assert!(queue.pending.is_empty());
}

#[test]
fn crash_recovery_resend_idempotency_with_preseeded_consumed() -> TestResult {
    let (tx, mut rx) = prompt_queue();
    let id_old = PromptId::now_v7();
    let id_new = PromptId::now_v7();

    let mut queue = PromptPendingQueue {
        pending: Vec::new(),
        consumed: HashSet::from([id_old]),
    };

    tx.send(QueueRecord::Push {
        prompt: user_prompt(id_old, 100, Delivery::Steering, "already sent before crash"),
        follow_up: FollowUpMode::Single,
    })?;
    tx.send(QueueRecord::Push {
        prompt: user_prompt(id_new, 101, Delivery::Steering, "unclaimed before crash"),
        follow_up: FollowUpMode::Single,
    })?;

    let drops = drain_and_reduce(&mut rx, &mut queue);
    assert_eq!(
        drops,
        vec![QueueRecordDropped {
            id: id_old,
            record: QueueRecordKind::Push,
            reason: DropReason::AlreadyConsumed,
        }]
    );

    let claimed = claim_steering(&mut queue);
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed.first().map(|p| p.id), Some(id_new));
    Ok(())
}

#[test]
fn hold_and_unhold_freeze_in_place_and_reject_stale_or_unknown() {
    let mut queue = PromptPendingQueue::default();
    let id1 = PromptId::now_v7();
    let id2 = PromptId::now_v7();
    let unknown = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: unknown,
                at: ts(10),
            },
        ),
        Some(QueueRecordDropped {
            id: unknown,
            record: QueueRecordKind::Hold,
            reason: DropReason::UnknownId,
        })
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: unknown,
                at: ts(10),
            },
        ),
        Some(QueueRecordDropped {
            id: unknown,
            record: QueueRecordKind::Unhold,
            reason: DropReason::UnknownId,
        })
    );

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id1, 100, Delivery::Steering, "p1"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id2, 101, Delivery::Steering, "p2"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );

    // Equal and earlier timestamps are rejected as Stale.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: id1,
                at: ts(100),
            },
        ),
        Some(QueueRecordDropped {
            id: id1,
            record: QueueRecordKind::Hold,
            reason: DropReason::Stale,
        })
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: id1,
                at: ts(99),
            },
        ),
        Some(QueueRecordDropped {
            id: id1,
            record: QueueRecordKind::Hold,
            reason: DropReason::Stale,
        })
    );

    // Newer timestamp freezes id1 in place.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: id1,
                at: ts(110),
            },
        ),
        None
    );
    assert_eq!(queue.pending.first().map(|e| e.held), Some(true));

    // Stale unhold is rejected.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: id1,
                at: ts(110),
            },
        ),
        Some(QueueRecordDropped {
            id: id1,
            record: QueueRecordKind::Unhold,
            reason: DropReason::Stale,
        })
    );
    assert_eq!(queue.pending.first().map(|e| e.held), Some(true));

    // Steering claims id2 while id1 stays frozen.
    let claimed = claim_steering(&mut queue);
    assert_eq!(claimed.iter().map(|p| p.id).collect::<Vec<_>>(), vec![id2]);
    assert_eq!(queue.pending.len(), 1);
    assert_eq!(queue.pending.first().map(|e| e.prompt.id), Some(id1));

    // Unhold with newer timestamp makes id1 claimable.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: id1,
                at: ts(120),
            },
        ),
        None
    );
    let claimed = claim_steering(&mut queue);
    assert_eq!(claimed.iter().map(|p| p.id).collect::<Vec<_>>(), vec![id1]);
    assert!(queue.pending.is_empty());
}

#[test]
fn replace_preserves_order_auto_unholds_and_supports_dynamic_retyping() {
    let mut queue = PromptPendingQueue::default();
    let f1 = PromptId::now_v7();
    let f2 = PromptId::now_v7();
    let s1 = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(f1, 100, Delivery::FollowUp, "f1"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(f2, 101, Delivery::FollowUp, "f2"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(s1, 102, Delivery::Steering, "s1"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );

    // Freeze f2, then replace it promoting FollowUp -> Steering (also auto-unholds).
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: f2,
                at: ts(105)
            }
        ),
        None
    );
    assert_eq!(queue.pending.get(1).map(|e| e.held), Some(true));

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(f2, 110, Delivery::Steering, "f2 promoted"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    // Position preserved: [f1, f2(Steering, unheld), s1(Steering)].
    assert_eq!(
        queue
            .pending
            .iter()
            .map(|e| e.prompt.id)
            .collect::<Vec<_>>(),
        vec![f1, f2, s1]
    );
    assert_eq!(queue.pending.get(1).map(|e| e.held), Some(false));

    // Demote s1 from Steering -> FollowUp.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(s1, 112, Delivery::FollowUp, "s1 demoted"),
                follow_up: FollowUpMode::Merge,
            },
        ),
        None
    );

    // Claim steering: only promoted f2 is claimed.
    let steering = claim_steering(&mut queue);
    assert_eq!(steering.len(), 1);
    assert_eq!(steering.first().map(|p| p.id), Some(f2));
    assert_eq!(
        steering.first().map(Prompt::text_content),
        Some("f2 promoted".to_owned())
    );

    // Remaining FollowUps keep their original order: [f1(Single), s1(Merge)].
    assert_eq!(
        queue
            .pending
            .iter()
            .map(|e| e.prompt.id)
            .collect::<Vec<_>>(),
        vec![f1, s1]
    );
    let first_fu = claim_follow_up(&mut queue);
    assert_eq!(first_fu.iter().map(|p| p.id).collect::<Vec<_>>(), vec![f1]);
    let second_fu = claim_follow_up(&mut queue);
    assert_eq!(second_fu.iter().map(|p| p.id).collect::<Vec<_>>(), vec![s1]);
    assert_eq!(
        second_fu.first().map(Prompt::text_content),
        Some("s1 demoted".to_owned())
    );
}

#[test]
fn replace_enforces_identity_immutability_and_preserves_state_on_rejection() {
    let mut queue = PromptPendingQueue::default();
    let id = PromptId::now_v7();
    let unknown = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(unknown, 100, Delivery::Steering, "missing"),
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id: unknown,
            record: QueueRecordKind::Replace,
            reason: DropReason::UnknownId,
        })
    );

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id, 100, Delivery::Steering, "orig"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(&mut queue, QueueRecord::Hold { id, at: ts(110) }),
        None
    );

    // Tampering with source is rejected without mutating held or latest.
    let bad_source = Prompt {
        id,
        source: PromptSource::SystemInjection,
        delivery: Delivery::Steering,
        created_at: ts(200),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text("spoof source")],
    };
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: bad_source,
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Replace,
            reason: DropReason::IdentityChanged,
        })
    );

    // Tampering with trust is rejected without mutating held or latest.
    let bad_trust = Prompt {
        id,
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: ts(200),
        trust: TrustLevel::External,
        content: vec![PromptContent::text("spoof trust")],
    };
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: bad_trust,
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Replace,
            reason: DropReason::IdentityChanged,
        })
    );

    // Entry is still held at ts(110) with "orig".
    assert_eq!(queue.pending.first().map(|e| e.held), Some(true));
    assert_eq!(queue.pending.first().map(|e| e.latest), Some(ts(110)));
    assert_eq!(
        queue.pending.first().map(|e| e.prompt.text_content()),
        Some("orig".to_owned())
    );

    // Stale replace (110 <= 110) is rejected.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(id, 110, Delivery::Steering, "stale"),
                follow_up: FollowUpMode::Single,
            },
        ),
        Some(QueueRecordDropped {
            id,
            record: QueueRecordKind::Replace,
            reason: DropReason::Stale,
        })
    );

    // Legitimate replace at ts(120) succeeds (proving rejected ts(200) did not pollute latest).
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(id, 120, Delivery::Steering, "valid"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(queue.pending.first().map(|e| e.held), Some(false));
    assert_eq!(
        queue.pending.first().map(|e| e.prompt.text_content()),
        Some("valid".to_owned())
    );
}

#[test]
fn replace_payload_survives_subsequent_hold_and_unhold() {
    let mut queue = PromptPendingQueue::default();
    let id = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id, 100, Delivery::Steering, "v1"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Replace {
                prompt: user_prompt(id, 110, Delivery::Steering, "v2"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(&mut queue, QueueRecord::Hold { id, at: ts(120) }),
        None
    );
    assert!(claim_steering(&mut queue).is_empty());

    assert_eq!(
        apply_record(&mut queue, QueueRecord::Unhold { id, at: ts(130) }),
        None
    );
    let claimed = claim_steering(&mut queue);
    assert_eq!(
        claimed.first().map(Prompt::text_content),
        Some("v2".to_owned())
    );
}

#[test]
fn remove_handles_active_held_stale_and_unknown() {
    let mut queue = PromptPendingQueue::default();
    let id1 = PromptId::now_v7();
    let id2 = PromptId::now_v7();
    let unknown = PromptId::now_v7();

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Remove {
                id: unknown,
                at: ts(50),
            },
        ),
        Some(QueueRecordDropped {
            id: unknown,
            record: QueueRecordKind::Remove,
            reason: DropReason::UnknownId,
        })
    );

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id1, 100, Delivery::Steering, "a"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Push {
                prompt: user_prompt(id2, 101, Delivery::FollowUp, "b"),
                follow_up: FollowUpMode::Single,
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: id2,
                at: ts(110)
            }
        ),
        None
    );

    // Stale remove on id1.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Remove {
                id: id1,
                at: ts(100),
            },
        ),
        Some(QueueRecordDropped {
            id: id1,
            record: QueueRecordKind::Remove,
            reason: DropReason::Stale,
        })
    );
    assert_eq!(queue.pending.len(), 2);

    // Remove held id2 succeeds.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Remove {
                id: id2,
                at: ts(115),
            },
        ),
        None
    );
    assert_eq!(queue.pending.len(), 1);
    assert!(!queue.consumed.contains(&id2));

    // Second remove on id2 returns UnknownId (not AlreadyConsumed).
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Remove {
                id: id2,
                at: ts(120),
            },
        ),
        Some(QueueRecordDropped {
            id: id2,
            record: QueueRecordKind::Remove,
            reason: DropReason::UnknownId,
        })
    );

    // Remove id1 succeeds.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Remove {
                id: id1,
                at: ts(120),
            },
        ),
        None
    );
    assert!(queue.pending.is_empty());
}

#[test]
fn follow_up_single_merge_and_hold_boundaries() {
    let mut queue = PromptPendingQueue::default();
    let f_held_head = PromptId::now_v7();
    let m1 = PromptId::now_v7();
    let m2 = PromptId::now_v7();
    let s_barrier = PromptId::now_v7();
    let m3 = PromptId::now_v7();
    let m4_held = PromptId::now_v7();
    let m5 = PromptId::now_v7();
    let s_held = PromptId::now_v7();
    let m6 = PromptId::now_v7();

    let items = [
        (f_held_head, 100, Delivery::FollowUp, FollowUpMode::Single),
        (m1, 101, Delivery::FollowUp, FollowUpMode::Merge),
        (m2, 102, Delivery::FollowUp, FollowUpMode::Merge),
        (s_barrier, 103, Delivery::FollowUp, FollowUpMode::Single),
        (m3, 104, Delivery::FollowUp, FollowUpMode::Merge),
        (m4_held, 105, Delivery::FollowUp, FollowUpMode::Merge),
        (m5, 106, Delivery::FollowUp, FollowUpMode::Merge),
        (s_held, 107, Delivery::Steering, FollowUpMode::Single),
        (m6, 108, Delivery::FollowUp, FollowUpMode::Merge),
    ];
    for (id, at, delivery, mode) in items {
        assert_eq!(
            apply_record(
                &mut queue,
                QueueRecord::Push {
                    prompt: user_prompt(id, at, delivery, "x"),
                    follow_up: mode,
                },
            ),
            None
        );
    }

    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: f_held_head,
                at: ts(200),
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: m4_held,
                at: ts(200),
            },
        ),
        None
    );
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: s_held,
                at: ts(200),
            },
        ),
        None
    );

    // 1. Skips held head f_held_head, merges [m1, m2], stops at s_barrier.
    let batch1 = claim_follow_up(&mut queue);
    assert_eq!(
        batch1.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![m1, m2]
    );

    // 2. Claims s_barrier alone.
    let batch2 = claim_follow_up(&mut queue);
    assert_eq!(
        batch2.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![s_barrier]
    );

    // 3. Claims m3 alone because m4_held breaks merge adjacency.
    let batch3 = claim_follow_up(&mut queue);
    assert_eq!(batch3.iter().map(|p| p.id).collect::<Vec<_>>(), vec![m3]);

    // 4. Unhold m4_held -> now [m4_held, m5] merge together and stop at s_held.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: m4_held,
                at: ts(210),
            },
        ),
        None
    );
    let batch4 = claim_follow_up(&mut queue);
    assert_eq!(
        batch4.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![m4_held, m5]
    );

    // 5. Claims m6 while f_held_head and s_held remain frozen.
    let batch5 = claim_follow_up(&mut queue);
    assert_eq!(batch5.iter().map(|p| p.id).collect::<Vec<_>>(), vec![m6]);

    // 6. No unheld FollowUp left.
    assert!(claim_follow_up(&mut queue).is_empty());
    assert_eq!(
        queue
            .pending
            .iter()
            .map(|e| e.prompt.id)
            .collect::<Vec<_>>(),
        vec![f_held_head, s_held]
    );

    // 7. Unhold f_held_head -> claimed next.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: f_held_head,
                at: ts(220),
            },
        ),
        None
    );
    let batch6 = claim_follow_up(&mut queue);
    assert_eq!(
        batch6.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![f_held_head]
    );
}

#[test]
fn claim_by_id_preempts_single_item_preserving_rest_and_respects_hold() {
    let mut queue = PromptPendingQueue::default();
    let id1 = PromptId::now_v7();
    let id2 = PromptId::now_v7();
    let id3 = PromptId::now_v7();

    for (id, at, delivery) in [
        (id1, 100, Delivery::Steering),
        (id2, 101, Delivery::FollowUp),
        (id3, 102, Delivery::FollowUp),
    ] {
        assert_eq!(
            apply_record(
                &mut queue,
                QueueRecord::Push {
                    prompt: user_prompt(id, at, delivery, "msg"),
                    follow_up: FollowUpMode::Single,
                },
            ),
            None
        );
    }

    // Held entry cannot be preempted.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Hold {
                id: id2,
                at: ts(110)
            }
        ),
        None
    );
    assert_eq!(claim_by_id(&mut queue, id2), None);
    assert_eq!(queue.pending.len(), 3);

    // Unhold then preempt id2 from the middle, keeping [id1, id3] intact.
    assert_eq!(
        apply_record(
            &mut queue,
            QueueRecord::Unhold {
                id: id2,
                at: ts(115),
            },
        ),
        None
    );
    let preempted = claim_by_id(&mut queue, id2);
    assert_eq!(preempted.map(|p| p.id), Some(id2));
    assert!(queue.consumed.contains(&id2));
    assert_eq!(
        queue
            .pending
            .iter()
            .map(|e| e.prompt.id)
            .collect::<Vec<_>>(),
        vec![id1, id3]
    );

    // Claiming an already-consumed or unknown id returns None.
    assert_eq!(claim_by_id(&mut queue, id2), None);
    assert_eq!(claim_by_id(&mut queue, PromptId::now_v7()), None);
}

#[tokio::test]
async fn recv_and_reduce_coalesces_burst_and_terminates_after_drain() -> TestResult {
    let (tx, mut rx) = prompt_queue();
    let mut queue = PromptPendingQueue::default();
    let id = PromptId::now_v7();

    // Pre-enqueue Push + Hold together before awaiting recv_and_reduce.
    tx.send(QueueRecord::Push {
        prompt: user_prompt(id, 100, Delivery::Steering, "editing"),
        follow_up: FollowUpMode::Single,
    })?;
    tx.send(QueueRecord::Hold { id, at: ts(105) })?;

    let drops = timeout(Duration::from_secs(1), recv_and_reduce(&mut rx, &mut queue))
        .await?
        .ok_or("expected batch")?;
    assert!(drops.is_empty());
    // Burst coalesced: entry is already held, never leaked as claimable.
    assert!(claim_steering(&mut queue).is_empty());
    assert_eq!(queue.pending.len(), 1);
    assert_eq!(queue.pending.first().map(|e| e.held), Some(true));

    // Spawn async sender that unholds then drops tx.
    let handle = tokio::spawn(async move {
        yield_now().await;
        let send_res = tx.send(QueueRecord::Unhold { id, at: ts(110) });
        assert!(send_res.is_ok());
        drop(tx);
    });

    let drops2 = timeout(Duration::from_secs(1), recv_and_reduce(&mut rx, &mut queue))
        .await?
        .ok_or("expected unhold batch")?;
    assert!(drops2.is_empty());
    assert_eq!(claim_steering(&mut queue).len(), 1);

    handle.await?;

    // Channel closed and drained -> returns None.
    let eof = timeout(Duration::from_secs(1), recv_and_reduce(&mut rx, &mut queue)).await?;
    assert_eq!(eof, None);
    Ok(())
}

#[test]
fn close_rejects_new_sends_while_draining_buffered_records() -> TestResult {
    let (tx, mut rx) = prompt_queue();
    let mut queue = PromptPendingQueue::default();
    let id1 = PromptId::now_v7();
    let id2 = PromptId::now_v7();

    tx.send(QueueRecord::Push {
        prompt: user_prompt(id1, 100, Delivery::Steering, "before close"),
        follow_up: FollowUpMode::Single,
    })?;

    rx.close();
    assert!(tx.is_closed());

    let rejected = tx.send(QueueRecord::Push {
        prompt: user_prompt(id2, 101, Delivery::Steering, "after close"),
        follow_up: FollowUpMode::Single,
    });
    assert!(rejected.is_err());

    let drops = drain_and_reduce(&mut rx, &mut queue);
    assert!(drops.is_empty());
    let claimed = claim_steering(&mut queue);
    assert_eq!(claimed.iter().map(|p| p.id).collect::<Vec<_>>(), vec![id1]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_multi_producer_lock_free_writes() -> TestResult {
    let (tx, mut rx) = prompt_queue();
    let mut queue = PromptPendingQueue::default();

    let producers = 8usize;
    let per_producer = 100usize;
    let mut expected_ids = HashSet::with_capacity(producers * per_producer);
    let mut tasks = JoinSet::new();

    for p in 0..producers {
        let sender = tx.clone();
        let mut ids = Vec::with_capacity(per_producer);
        for i in 0..per_producer {
            let id = PromptId::now_v7();
            expected_ids.insert(id);
            ids.push((id, (p * per_producer + i) as i64));
        }
        tasks.spawn(async move {
            for (idx, (id, base_ts)) in ids.into_iter().enumerate() {
                let delivery = if idx % 2 == 0 {
                    Delivery::Steering
                } else {
                    Delivery::FollowUp
                };
                let send_ok = sender.send(QueueRecord::Push {
                    prompt: user_prompt(id, base_ts * 10, delivery, "init"),
                    follow_up: FollowUpMode::Merge,
                });
                assert!(send_ok.is_ok());

                // Also append a duplicate push (must be dropped cleanly).
                let dup_ok = sender.send(QueueRecord::Push {
                    prompt: user_prompt(id, base_ts * 10 + 1, delivery, "dup"),
                    follow_up: FollowUpMode::Merge,
                });
                assert!(dup_ok.is_ok());

                // Replace with newer timestamp.
                let rep_ok = sender.send(QueueRecord::Replace {
                    prompt: user_prompt(id, base_ts * 10 + 2, delivery, "updated"),
                    follow_up: FollowUpMode::Merge,
                });
                assert!(rep_ok.is_ok());
            }
        });
    }
    drop(tx);

    let mut total_drops = Vec::new();
    let mut claimed_ids = HashSet::new();
    let mut claimed_before_replace = 0usize;

    while let Some(drops) = recv_and_reduce(&mut rx, &mut queue).await {
        total_drops.extend(drops);
        for prompt in claim_steering(&mut queue) {
            let text = prompt.text_content();
            assert!(text == "init" || text == "updated");
            if text == "init" {
                claimed_before_replace += 1;
            }
            assert!(claimed_ids.insert(prompt.id));
        }
    }

    while let Some(joined) = tasks.join_next().await {
        joined?;
    }

    // Drain any remaining steering and all follow-ups (all producers finished, so FollowUps are updated).
    for prompt in claim_steering(&mut queue) {
        let text = prompt.text_content();
        assert!(text == "init" || text == "updated");
        if text == "init" {
            claimed_before_replace += 1;
        }
        assert!(claimed_ids.insert(prompt.id));
    }
    loop {
        let batch = claim_follow_up(&mut queue);
        if batch.is_empty() {
            break;
        }
        for prompt in batch {
            assert_eq!(prompt.text_content(), "updated");
            assert!(claimed_ids.insert(prompt.id));
        }
    }

    assert!(queue.pending.is_empty());
    assert_eq!(claimed_ids, expected_ids);
    assert_eq!(queue.consumed, expected_ids);
    // Exact conservation: 1 duplicate push drop per id + 1 late replace drop per mid-flight steering claim.
    assert_eq!(
        total_drops.len(),
        producers * per_producer + claimed_before_replace
    );
    for drop_item in &total_drops {
        assert!(matches!(
            drop_item.reason,
            DropReason::DuplicatePush | DropReason::AlreadyConsumed
        ));
    }
    Ok(())
}

#[test]
fn serde_roundtrip_for_queue_records_and_diagnostics() -> TestResult {
    let id = PromptId::now_v7();
    let records = [
        QueueRecord::Push {
            prompt: user_prompt(id, 100, Delivery::Steering, "hi"),
            follow_up: FollowUpMode::Single,
        },
        QueueRecord::Replace {
            prompt: user_prompt(id, 110, Delivery::FollowUp, "edited"),
            follow_up: FollowUpMode::Merge,
        },
        QueueRecord::Hold { id, at: ts(115) },
        QueueRecord::Unhold { id, at: ts(120) },
        QueueRecord::Remove { id, at: ts(125) },
    ];

    for record in records {
        let encoded = serde_json::to_string(&record)?;
        let decoded: QueueRecord = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, record);
    }

    let hold_json = serde_json::to_value(QueueRecord::Hold { id, at: ts(42) })?;
    assert_eq!(hold_json.get("op"), Some(&json!("hold")));

    let pending = PendingPrompt {
        prompt: user_prompt(id, 100, Delivery::FollowUp, "p"),
        follow_up: FollowUpMode::Merge,
        held: true,
        latest: ts(115),
    };
    let pending_json = serde_json::to_string(&pending)?;
    let decoded_pending: PendingPrompt = serde_json::from_str(&pending_json)?;
    assert_eq!(decoded_pending, pending);

    let dropped = QueueRecordDropped {
        id,
        record: QueueRecordKind::Replace,
        reason: DropReason::IdentityChanged,
    };
    let dropped_json = serde_json::to_string(&dropped)?;
    let decoded_dropped: QueueRecordDropped = serde_json::from_str(&dropped_json)?;
    assert_eq!(decoded_dropped, dropped);
    Ok(())
}
