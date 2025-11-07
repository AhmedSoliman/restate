// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::Poll;
use std::task::Waker;

use hashbrown::HashMap;
use pin_project::pin_project;
use tracing::info;

use restate_storage_api::StorageError;
use restate_storage_api::vqueue_table::VQueueStore;
use restate_storage_api::vqueue_table::metadata::VQueueMeta;
use restate_types::clock::UniqueTimestamp;
use restate_types::vqueue::VQueueId;

use crate::VQueues;
use crate::inbox::EventDetails;
use crate::inbox::InboxEvent;
use crate::scheduler::vqueue_state::Aftermath;
use crate::vqueue_config::VQueueConfig;

use super::Decision;
use super::vqueue_state::Eligibility;
use super::vqueue_state::VQueueState;

#[pin_project]
pub struct DRRScheduler<S: VQueueStore> {
    eligible: VecDeque<VQueueId>,
    // mapping of vqueue_id -> vqueue_state for all non-empty vqueues
    q: HashMap<VQueueId, VQueueState<S>>,
    // todo: add states for each vqueue
    // note: hot field
    global_sched_round: i32,
    waker: Waker,
    // NOTE: Keep this at the end since it needs to outlive all readers.
    storage: S,
}

impl<S> DRRScheduler<S>
where
    S: VQueueStore,
    S::Item: std::fmt::Debug,
{
    pub fn new(storage: S, vqueues: VQueues<'_>) -> Self {
        let num_active_vqueues = vqueues.num_active_vqueues();
        let mut q = HashMap::with_capacity(num_active_vqueues);
        let mut eligible = VecDeque::with_capacity(num_active_vqueues);

        for (qid, meta) in vqueues.iter_vqueues() {
            let vqueue = VQueueState::new();
            info!(
                "ACTIVE Vqueue {:?} (waiting={}, running={})",
                qid,
                vqueue.num_ready(meta),
                meta.num_running()
            );

            // We init all active vqueues as eligible first
            eligible.push_front(*qid);
            q.insert(*qid, vqueue);
        }

        Self {
            q,
            eligible,
            global_sched_round: 1,
            waker: Waker::noop().clone(),
            storage,
        }
    }

    pub fn poll_schedule_next(
        mut self: Pin<&mut Self>,
        now: UniqueTimestamp,
        cx: &mut std::task::Context<'_>,
        vqueues: VQueues<'_>,
    ) -> Poll<Result<Decision<S::Item>, StorageError>> {
        let mut iterations = 0;
        let configs = vqueues.config_pool();

        loop {
            iterations += 1;
            let this = self.as_mut().project();
            let Some(qid) = this.eligible.pop_front() else {
                info!(
                    "NO ELIGIBLE VQUEUES, total vqueues={}, same-waker? {}",
                    self.q.len(),
                    cx.waker().will_wake(cx.waker())
                );

                // Return pending, but what do we need to sleep on?
                // todo: very important.
                self.waker.clone_from(cx.waker());
                return Poll::Pending;
            };

            let meta = vqueues.get_vqueue(&qid).unwrap();
            let qstate = this.q.get_mut(&qid).unwrap();
            let config = configs.find(&qid.parent);

            let (decision, aftermath) = qstate.pick_next(
                now,
                &qid,
                &this.storage,
                meta,
                config,
                this.global_sched_round,
            )?;

            match aftermath {
                Aftermath::Eligibility(Eligibility::EligibleNow) => {
                    this.eligible.push_front(qid);
                }
                Aftermath::Eligibility(Eligibility::EligibleAt(ts)) => {
                    todo!()
                }
                Aftermath::Eligibility(Eligibility::NotEligible) => {
                    // that's okay, we already popped it from the eligible ring
                }
                Aftermath::Capacity(capacity) => todo!(),
                Aftermath::CoopBudgetExhausted => {
                    this.eligible.push_back(qid);
                }
            }
            // do we have a decision?
            if !decision.is_empty() {
                info!(
                    "[{iterations}] scheduler_decision: returning: {:?}",
                    decision
                );
                return Poll::Ready(Ok(decision));
            }
        }
    }

    fn refresh_eligibility(
        &mut self,
        qid: &VQueueId,
        meta: &VQueueMeta,
        config: &VQueueConfig,
        now: UniqueTimestamp,
    ) -> Result<(), StorageError> {
        let Some(qs) = self.q.get_mut(qid) else {
            return Ok(());
        };

        let existing = self.eligible.iter().position(|&x| &x == qid);

        match (
            qs.check_eligibility(qid, &self.storage, now, meta, config)?,
            existing,
        ) {
            (Eligibility::EligibleNow, None) => {
                info!("vqueue became eligible {:?}", qid);
                self.eligible.push_back(qid.clone());
                self.wake_up();
            }
            (Eligibility::NotEligible, Some(pos)) => {
                info!("vqueue is now not eligible {:?}", qid);
                self.eligible.remove(pos);
            }
            (Eligibility::EligibleAt(ts), Some(pos)) => {
                if ts > now {
                    self.eligible.remove(pos);
                    // schedule eligibility check
                }
            }
            (Eligibility::EligibleAt(ts), None) => {
                // schedule eligibility check
            }
            (Eligibility::EligibleNow, Some(_)) => {
                // do nothing
            }
            (Eligibility::NotEligible, None) => {
                // do nothing
            }
        }

        Ok(())
    }

    pub fn notify_changed_meta(
        &mut self,
        vqueues: VQueues<'_>,
        qid: &VQueueId,
        at: UniqueTimestamp,
    ) {
        if !self.q.contains_key(qid) {
            info!("just learned about vqueue {:?}", qid);
            let qstate = VQueueState::new_empty(self.global_sched_round);
            self.q.insert(*qid, qstate);
            //self.refresh_eligibility(qid, meta, configs.find(&qid.parent), at);
        } else {
            // todo: maybe eligibility has changed?
        }
    }

    pub fn on_inbox_event(
        &mut self,
        vqueues: VQueues<'_>,
        event: &InboxEvent<S::Item>,
    ) -> Result<(), StorageError> {
        let qid = event.qid;
        let ts = event.ts;
        match event.details {
            EventDetails::Enqueued(ref item) => {
                let qstate = self.q.get_mut(&qid).expect("vqueue must be known");
                qstate.notify_enqueued(item);
                // does that affect eligibility?
                let config = vqueues.config_pool().find(&qid.parent);
                let meta = vqueues.get_vqueue(&qid).unwrap();
                self.refresh_eligibility(&qid, meta, config, ts)?;
            }
            EventDetails::RunAttemptPermitted(ref item) => {
                let qstate = self.q.get_mut(&qid).expect("vqueue must be known");
                if qstate.notify_assignment_confirmed(item) {
                    info!("assignment confirmed: {:?}", item);
                }
                // does that affect eligibility?
                let config = vqueues.config_pool().find(&qid.parent);
                let meta = vqueues.get_vqueue(&qid).unwrap();
                self.refresh_eligibility(&qid, meta, config, ts)?;
            }
            EventDetails::RunAttemptRejected { item_hash } => {
                info!("assignment rejected: {item_hash}");
                let qstate = self.q.get_mut(&qid).expect("vqueue must be known");
                if qstate.notify_assignment_rejected(item_hash) {
                    info!("assignment rejected and deleted: {item_hash}");
                } else {
                    info!("assignment rejected but not deleted: {item_hash}");
                }
                // does that affect eligibility?
                let config = vqueues.config_pool().find(&qid.parent);
                let meta = vqueues.get_vqueue(&qid).unwrap();
                self.refresh_eligibility(&qid, meta, config, ts)?;
            }
            EventDetails::Removed { item_hash } => {
                info!("removed from inbox: {item_hash}");
            }
        }
        Ok(())
    }

    fn wake_up(&mut self) {
        self.waker.wake_by_ref();
    }
}
