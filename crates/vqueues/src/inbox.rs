// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use tracing::{info, trace};

use restate_storage_api::StorageError;
use restate_storage_api::vqueue_table::metadata::{VQueueMetaUpdates, VQueueStatus};
use restate_storage_api::vqueue_table::{
    EntryCard, InboxEntry, InboxItem, ReadVQueueTable, Stage, VisibleAt, WriteVQueueTable, metadata,
};
use restate_types::clock::UniqueTimestamp;
use restate_types::vqueue::{EffectivePriority, VQueueId};

use crate::{VQueueEvent, VQueuesCache};

// VQueue
//
// source of truth. Something to see all entriess in the vqueue (modulo completed/failed?)
// ordered by their run_at.
// --> needs more thought.
// vq | PKEY | QID | RUN_AT | LSN | TYPE_TAG | ENTRY_ID. Just the list of ids in the queue.
// PRIORITY = 0 is the highest priority.

// Entries
// entries | PKEY | TTAG | ENTRY_ID -> {status, accumulator}

// VQueue Indexes
//   i_inbox | PKEY | QID | VISIBLE_AT | PRIORITY | LSN | TTAG | ENTRY_ID
//    -> shipped to invoker, after acquiring capacity slot.
//   i_running | PKEY | QID | RUN_AT | PRIORITY | LSN | TTAG | ENTRY_ID
//    -> paused or suspended. on resumption, we put back on inbox, use run_at that's immediate.
//   i_parked | PKEY | QID | PRIORITY | LSN | TTAG | ENTRY_ID -> {status}
//   // see completed by queue source ordered by recently completed first.
//   i_completed | PKEY | Q_SRC_ID | COMPLETED_AT_INVERTED | COMPLETION_LSN | Q_INSTANCE | TTAG | ENTRY_ID
//
//   tokens | PKEY | QID | TTAG | ENTRY_ID -> <status>
//   --> VQueues that may become eligible.
//   active_vqueue PKEY | QID
//
//   park empty vqueue_meta in there for garbage collection either immediately or after some time.
//   empty_vqueue | PKEY | QID
//
// OPTIONAL (item index by status)
// entries | PKEY | status | TTAG | ENTRY_ID -> {status, accumulator}
// OPTIONAL (empty vqueues)
//   park empty vqueue_meta in there for garbage collection either immediately or after some time.

// i_inbox | PKEY | QID | VISIBLE_AT | PRIORITY | LSN | TTAG | ENTRY_ID

// given an operation, describe the storage changes that need to be made and emit effects
// to allow the scheduler to cache.
pub struct VQueuesInbox<'a, A, S> {
    qid: VQueueId,
    storage: &'a mut S,
    cache: &'a mut VQueuesCache,
    // action collector is only available if we have a scheduler to notify
    action_collector: Option<&'a mut Vec<A>>,
}

impl<'a, A, S> VQueuesInbox<'a, A, S>
where
    A: From<VQueueEvent<InboxItem>> + 'static,
    S: WriteVQueueTable + ReadVQueueTable,
{
    pub fn new(
        qid: VQueueId,
        storage: &'a mut S,
        cache: &'a mut VQueuesCache,
        action_collector: Option<&'a mut Vec<A>>,
    ) -> Self {
        Self {
            qid,
            storage,
            cache,
            action_collector,
        }
    }

    // todo:  accept any futher information about the entry (when to expire, or enqueue conditions)
    pub async fn enqueue_new(
        &mut self,
        at: UniqueTimestamp,
        card: EntryCard,
    ) -> Result<(), StorageError> {
        // todo: Perform enqueue validations:
        // - Can admit? (bounds check, is_sealed, etc.)
        let mut updates = VQueueMetaUpdates::default();
        updates.push(
            at,
            metadata::Action::EnqueueNew {
                priority: card.priority,
            },
        );

        // Update cache
        let (status_before, status_after) = self
            .cache
            .apply_updates(self.storage, &self.qid, &updates)
            .await?;

        // Update vqueue meta in storage
        self.storage.update_vqueue(&self.qid, &updates);

        let inbox_entry = InboxEntry::new(card.priority);

        // We need to add the entry into the inbox vqueue.
        // todo: add to the general vqueue prefix (that includes all entries regardless of stage)
        self.storage
            .put_inbox_entry(&self.qid, Stage::Inbox, card.clone(), &inbox_entry);

        trace!("Adding new inbox entry: {card:?}");

        // do not keep putting the same queue if it's already known to be active
        if status_before == VQueueStatus::Empty
            && matches!(status_after, VQueueStatus::Active | VQueueStatus::Paused)
        {
            // Components we need. PKEY, QID. We have all.
            info!("Marking vqueue {:?} as active", self.qid);
            self.storage.mark_queue_as_active(&self.qid);
        }

        if let Some(collector) = self.action_collector.as_deref_mut() {
            // Notify the scheduler that the vqueue meta might have changed
            collector.push(A::from(VQueueEvent::Meta { qid: self.qid, at }));
            // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
            // as fresh as possible.
            let inbox_events = InboxEvent::new(
                self.qid,
                at,
                EventDetails::Enqueued(InboxItem {
                    card,
                    entry: inbox_entry,
                }),
            );
            collector.push(A::from(VQueueEvent::from(inbox_events)));
        }

        Ok(())
    }

    pub async fn attempt_to_run(
        &mut self,
        at: UniqueTimestamp,
        card: EntryCard,
    ) -> Result<bool, StorageError> {
        tracing::info!("removing entry from inbox and placing it into running stage {card:?}");
        // Remove from inbox and move to ready
        let inbox_entry = self
            .storage
            .pop_inbox_entry(&self.qid, Stage::Inbox, card.clone())
            .await?;

        let Some(mut inbox_entry) = inbox_entry else {
            // If the inbox entry is not found. It means that the assignment
            // it means that the inbox entry was removed by other means. For instance,
            // the inbox entry was deleted by a kill/cancel call that happened between
            // the scheduler's decision to start and the RSM receiving the start command.
            //
            // We reject the start command and notify the scheduler via an inbox event.
            //
            if let Some(collector) = self.action_collector.as_deref_mut() {
                // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
                // as fresh as possible.
                tracing::error!("run attempt rejected {card:?}");
                let inbox_events = InboxEvent::new(
                    self.qid,
                    at,
                    EventDetails::RunAttemptRejected {
                        item_hash: card.unique_hash(),
                    },
                );
                collector.push(A::from(VQueueEvent::from(inbox_events)));
            }

            return Ok(false);
        };

        // todo:
        // there are other reasons why the attempt_to_run() call could fail.
        // - The start call will violate the vqueue's invariants:
        //   - We would be allocating more concurrency tokens than currently present.
        //   - We would be trying to start on a vqueue that's already paused or sealed.
        //   - We would be violating the start rate limit? (time since last start)
        //     (needs thinking re. start vs. end time and the time window for the rate limit)
        // Whatever we do, it needs to be deterministic as all followers must agree on the state of
        // this entry.
        //
        // This would require that we have access to the vqueue's parent configuration.

        let mut updates = VQueueMetaUpdates::default();
        if inbox_entry.was_never_attempted() {
            updates.push(
                at,
                metadata::Action::StartAttempt {
                    enqueued_at: Some(card.enqueued_at.to_unix_millis()),
                    priority: card.priority,
                },
            );
        } else {
            updates.push(
                at,
                metadata::Action::StartAttempt {
                    enqueued_at: None,
                    priority: card.priority,
                },
            );
        };

        // Update cache
        self.cache
            .apply_updates(self.storage, &self.qid, &updates)
            .await?;

        // Update vqueue meta in storage
        self.storage.update_vqueue(&self.qid, &updates);

        inbox_entry.increment_run_attempts();
        inbox_entry.hold_token();

        self.storage
            .put_inbox_entry(&self.qid, Stage::Run, card.clone(), &inbox_entry);

        trace!("Inbox entry is ready to run: {card:?}");

        if let Some(collector) = self.action_collector.as_deref_mut() {
            // Notify the scheduler that the vqueue meta might have changed
            collector.push(A::from(VQueueEvent::Meta { qid: self.qid, at }));
            // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
            // as fresh as possible.
            let inbox_events = InboxEvent::new(
                self.qid,
                at,
                EventDetails::RunAttemptPermitted(InboxItem {
                    card,
                    entry: inbox_entry,
                }),
            );
            collector.push(A::from(VQueueEvent::from(inbox_events)));
        }

        Ok(true)
    }

    /// Wake up moves the inbox entry from (parked) back into the waiting inbox.
    ///
    /// The most important detail is when moving the entry back into the inbox, we take special
    /// care of items that have been holding concurrency tokens while being parked. On wake ups,
    /// we upgrade their priority to P0 when placing them back, since they'll give back their
    /// tokens to the vqueue and we want to make sure that the scheduler wouldn't use those tokens
    /// for other entries.
    ///
    /// For other wake-ups, we place them back with their original priority.
    ///
    // todo: accept any futher information about the entry (when to expire, or enqueue conditions)
    pub async fn wake_up(
        &mut self,
        at: UniqueTimestamp,
        mut card: EntryCard,
    ) -> Result<WakeUpResult, StorageError> {
        // Remove from inbox and move to ready
        let inbox_entry = self
            .storage
            .pop_inbox_entry(&self.qid, Stage::Park, card.clone())
            .await?;

        let Some(inbox_entry) = inbox_entry else {
            return Ok(WakeUpResult::NotParked);
        };

        let new_priority = if inbox_entry.is_token_held() {
            EffectivePriority::P0
        } else {
            card.priority
        };

        let mut updates = VQueueMetaUpdates::default();
        updates.push(
            at,
            metadata::Action::WakeUp {
                token_held: inbox_entry.is_token_held(),
                priority: new_priority,
            },
        );

        // Update cache
        self.cache
            .apply_updates(self.storage, &self.qid, &updates)
            .await?;

        // Update vqueue meta in storage
        self.storage.update_vqueue(&self.qid, &updates);

        card.priority = new_priority;
        card.visible_at = VisibleAt::Now;

        // We add the entry back into the waiting inbox
        self.storage
            .put_inbox_entry(&self.qid, Stage::Inbox, card.clone(), &inbox_entry);

        trace!("Inbox entry is woken up and was added back to waiting inbox: {card:?}");

        if let Some(collector) = self.action_collector.as_deref_mut() {
            // Notify the scheduler that the vqueue meta might have changed
            collector.push(A::from(VQueueEvent::Meta { qid: self.qid, at }));
            // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
            // as fresh as possible.
            let inbox_events = InboxEvent::new(
                self.qid,
                at,
                EventDetails::Enqueued(InboxItem {
                    card: card.clone(),
                    entry: inbox_entry,
                }),
            );
            collector.push(A::from(VQueueEvent::from(inbox_events)));
        }

        Ok(WakeUpResult::Success(card))
    }

    /// To park an entry, the entry must be in the running inbox index.
    ///
    /// If `release_concurrency_token` is true, the parked entry will release its token, otherwise, it will
    /// retain it.
    pub async fn park(
        &mut self,
        at: UniqueTimestamp,
        card: EntryCard,
        release_concurrency_token: bool,
    ) -> Result<ParkResult, StorageError> {
        // Remove from inbox and move to ready
        let inbox_entry = self
            .storage
            .pop_inbox_entry(&self.qid, Stage::Run, card.clone())
            .await?;

        let Some(mut inbox_entry) = inbox_entry else {
            return Ok(ParkResult::NotRunning);
        };

        if release_concurrency_token {
            inbox_entry.release_held_token();
        }

        let mut updates = VQueueMetaUpdates::default();
        updates.push(
            at,
            metadata::Action::Park {
                release_concurrency_token,
            },
        );

        // Update cache
        self.cache
            .apply_updates(self.storage, &self.qid, &updates)
            .await?;

        // Update vqueue meta in storage
        self.storage.update_vqueue(&self.qid, &updates);

        // Restore original priority when parked in case it was changed by a previous wake-up
        // This makes it slighly easier to find the item.
        //
        // Not quite sure if this will be needed.
        // card.priority = inbox_entry.original_priority();

        // We add the entry back into the waiting inbox
        self.storage
            .put_inbox_entry(&self.qid, Stage::Park, card.clone(), &inbox_entry);

        trace!("Inbox entry is woken up and was added back to waiting inbox: {card:?}");

        if let Some(collector) = self.action_collector.as_deref_mut() {
            // Notify the scheduler that the vqueue meta might have changed
            collector.push(A::from(VQueueEvent::Meta { qid: self.qid, at }));
            // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
            // as fresh as possible.
            let inbox_events = InboxEvent::new(
                self.qid,
                at,
                EventDetails::Enqueued(InboxItem {
                    card,
                    entry: inbox_entry,
                }),
            );
            collector.push(A::from(VQueueEvent::from(inbox_events)));
        }

        Ok(ParkResult::Success)
    }

    /// Movement of a running entry back to the waiting inbox happens on failover of pp.
    pub async fn yield_running(
        &mut self,
        at: UniqueTimestamp,
        mut card: EntryCard,
    ) -> Result<MoveResult, StorageError> {
        // Remove from running and move to waiting
        let inbox_entry = self
            .storage
            .pop_inbox_entry(&self.qid, Stage::Run, card.clone())
            .await?;

        // In this particular case, we must treat the item as if it has its token held.
        let Some(inbox_entry) = inbox_entry else {
            return Ok(MoveResult::NotRunning);
        };

        // todo: Potentially conditional on the nature of this item. For instance, VOs might
        // require P0 since we don't want re-acquisition between run->wait->run.
        let new_priority = EffectivePriority::P0;

        // Not sure about that. we need to treat it similar to enqueue though, but it was already
        // running, probably needs its own metadata update action.
        let mut updates = VQueueMetaUpdates::default();
        updates.push(
            at,
            metadata::Action::YieldRunning {
                priority: new_priority,
            },
        );

        // Update cache
        self.cache
            .apply_updates(self.storage, &self.qid, &updates)
            .await?;

        // Update vqueue meta in storage
        self.storage.update_vqueue(&self.qid, &updates);

        card.priority = new_priority;
        card.visible_at = VisibleAt::Now;

        // We add the entry back into the waiting inbox
        self.storage
            .put_inbox_entry(&self.qid, Stage::Inbox, card.clone(), &inbox_entry);

        info!("Inbox entry was running and has yielded back to the waiting inbox: {card:?}");

        if let Some(collector) = self.action_collector.as_deref_mut() {
            // Notify the scheduler that the vqueue meta might have changed
            collector.push(A::from(VQueueEvent::Meta { qid: self.qid, at }));
            // Let the scheduler know about the new entry to keep its head-of-line cache of the vqueue
            // as fresh as possible.
            let inbox_events = InboxEvent::new(
                self.qid,
                at,
                EventDetails::Enqueued(InboxItem {
                    card,
                    entry: inbox_entry,
                }),
            );
            collector.push(A::from(VQueueEvent::from(inbox_events)));
        }

        Ok(MoveResult::Success)
    }
}

pub enum MoveResult {
    /// Perhaps is not parked?
    NotRunning,
    /// Includes the updated entry card if the wake-up resulted in a change
    Success,
}

pub enum WakeUpResult {
    /// Perhaps is not parked?
    NotParked,
    /// Includes the updated entry card if the wake-up resulted in a change
    Success(EntryCard),
}

pub enum ParkResult {
    /// Perhaps is not parked?
    NotRunning,
    Success,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventDetails<Item> {
    /// Entry is being enqueued for the first time
    Enqueued(Item),
    /// Scheduler should consider this card has running
    RunAttemptPermitted(Item),
    /// We cannot accept the run attempt request, notify the scheduler
    RunAttemptRejected { item_hash: u64 },
    /// Entry has been removed from the waiting inbox
    Removed { item_hash: u64 },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct InboxEvent<Item> {
    pub qid: VQueueId,
    pub ts: UniqueTimestamp,
    pub details: EventDetails<Item>,
}

impl<Item> InboxEvent<Item> {
    pub fn new(qid: VQueueId, at: UniqueTimestamp, details: EventDetails<Item>) -> Self {
        Self {
            qid,
            ts: at,
            details,
        }
    }
}
