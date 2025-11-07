// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use hashbrown::HashSet;
use tracing::info;

use restate_storage_api::StorageError;
use restate_storage_api::vqueue_table::metadata::VQueueMeta;
use restate_storage_api::vqueue_table::{VQueueCursor, VQueueEntry, VQueueStore, VisibleAt};
use restate_types::clock::UniqueTimestamp;
use restate_types::vqueue::VQueueId;

use super::Assignment;
use super::Decision;
use crate::scheduler::Action;
use crate::vqueue_config::VQueueConfig;

// weight of any vqueue compared to others; This can be later used to determine the relative
// priority/cost between vqueues.
const QUANTUM: i32 = super::INLINED_SIZE as i32;
// how much credit do we consume per item.
const COST: i32 = 1;

#[derive(derive_more::Debug)]
enum Reader<S: VQueueStore> {
    // Reader was never opened
    #[debug("New")]
    New,
    #[debug("Running")]
    Running(S::RunningReader),
    #[debug("Inbox")]
    Inbox(S::InboxReader),
    // reader was closed due to vqueue being empty. Note that this only happens
    // after we read the running and inbox.
    //
    // We can transition back to Reader::Inbox if new items have been added to the inbox
    // but we should not return to `Running`.
    #[debug("Closed")]
    Closed,
}

enum QueueItem<Item> {
    Running(Item),
    Inboxed(Item),
    None,
}

#[derive(Debug)]
enum HeadStatus<Item> {
    /// We need a seek+read to know the head.
    Unknown,
    /// The current cursor's head
    Known(Item),
    /// We know that we've reached the end of the vqueue
    Empty,
}

#[derive(Debug)]
pub struct VQueueState<S: VQueueStore> {
    reader: Reader<S>,
    // contains hashes (unique_hash)
    unconfirmed_assignments: HashSet<u64>,
    deficit: i32, // DRR, we take from it when we pick an entry and we add to it when vqueue is
    last_round: i32, // lazy accrual
    /// if set, it's the run timestamp of the front entry on the vqueue.
    next_visible_at: Option<UniqueTimestamp>,
    head: HeadStatus<S::Item>,
}

pub enum Capacity {}

pub enum Aftermath {
    // if Eligibility::EligibleNow, we will keep keep picking from the same vqueue on the next
    // round
    Eligibility(Eligibility),
    // We are yielding due to lack of capacity to run the head item(s)
    Capacity(Capacity),
    // If we are yielding due to budget exhaustion, we rotate the vqueue to give way to others
    CoopBudgetExhausted,
}

pub enum Eligibility {
    EligibleNow,
    EligibleAt(UniqueTimestamp),
    NotEligible,
}

impl<S> VQueueState<S>
where
    S: VQueueStore,
    S::Item: std::fmt::Debug,
{
    pub fn new() -> Self {
        Self {
            reader: Reader::New,
            unconfirmed_assignments: HashSet::new(),
            deficit: 0,
            last_round: 0,
            next_visible_at: None,
            head: HeadStatus::Unknown,
        }
    }

    pub fn new_empty(last_round: i32) -> Self {
        Self {
            reader: Reader::Closed,
            unconfirmed_assignments: HashSet::new(),
            deficit: 0,
            last_round,
            next_visible_at: None,
            head: HeadStatus::Empty,
        }
    }

    pub fn pick_next(
        &mut self,
        now: UniqueTimestamp,
        qid: &VQueueId,
        storage: &S,
        meta: &VQueueMeta,
        config: &VQueueConfig,
        global_sched_round: &mut i32,
    ) -> Result<(Decision<S::Item>, Aftermath), StorageError> {
        let mut action = Action::MoveToRunning;
        let mut assignment = Assignment::new(qid.clone());
        // after finishing picking, we need to know whether we are still eligible (now), or (later)
        // or if we lost eligibility.
        let aftermath = loop {
            if self.deficit >= COST {
                let head = match self.peek(storage, qid, meta)? {
                    QueueItem::Running(item) => {
                        // panic if chosen_entries is not empty and already_running is false
                        debug_assert!(
                            matches!(action, Action::ResumeAlreadyRunning) || assignment.is_empty()
                        );
                        action = Action::ResumeAlreadyRunning;
                        item
                    }
                    QueueItem::Inboxed(item) => {
                        if let VisibleAt::At(ts) = item.visible_at()
                            && ts > now
                        {
                            break Aftermath::Eligibility(Eligibility::EligibleAt(ts));
                        }
                        // If we have been reading "running" items, we would like to stop when
                        // we switch into inboxed since they will return a different decision.
                        if matches!(action, Action::ResumeAlreadyRunning) {
                            break Aftermath::Eligibility(Eligibility::EligibleNow);
                        } else {
                            item
                        }
                    }
                    QueueItem::None => {
                        // no more items in this vqueue. remove it from the running.
                        self.deficit = 0;
                        self.last_round = *global_sched_round;
                        break Aftermath::Eligibility(Eligibility::NotEligible);
                    }
                };

                // todo: we need to check if we _can_ ship this item or not, do we have the token for it,
                // and/or should we throttle its start time?
                // In other words, did we lose eligibility?

                // todo: this is where more checks for eligibility should happen
                if head.is_token_held()
                    || config
                        .concurrency()
                        .is_none_or(|limit| meta.tokens_used() < limit.get())
                {
                    // needed because head is a reference
                    let head = head.clone();
                    if matches!(action, Action::MoveToRunning) {
                        self.unconfirmed_assignments.insert(head.unique_hash());
                    }
                    assignment.push(head);
                    self.advance(storage, qid, meta)?;
                    self.deficit -= COST;
                    self.last_round = *global_sched_round;
                    *global_sched_round += 1;
                } else {
                    break Aftermath::Eligibility(Eligibility::NotEligible);
                }
            } else {
                self.deficit += QUANTUM;
                // cap credit to 10 times quanta
                self.deficit = self.deficit.min(QUANTUM * 10);
                *global_sched_round += 1;
                self.last_round = *global_sched_round;
                break Aftermath::CoopBudgetExhausted;
            }
        };

        let decision = Decision { action, assignment };
        Ok((decision, aftermath))
    }

    fn peek(
        &mut self,
        storage: &S,
        qid: &VQueueId,
        meta: &VQueueMeta,
    ) -> Result<QueueItem<&S::Item>, StorageError> {
        loop {
            match self.head {
                HeadStatus::Unknown => self.advance(storage, qid, meta)?,
                HeadStatus::Known(ref item) => {
                    if matches!(self.reader, Reader::Running(_)) {
                        return Ok(QueueItem::Running(item));
                    } else {
                        return Ok(QueueItem::Inboxed(item));
                    }
                }
                HeadStatus::Empty => return Ok(QueueItem::None),
            }
        }
    }

    fn advance(
        &mut self,
        storage: &S,
        qid: &VQueueId,
        meta: &VQueueMeta,
    ) -> Result<(), StorageError> {
        loop {
            match self.reader {
                Reader::New if meta.num_running() > 0 => {
                    info!("Seeking to first running entry");
                    let mut it = storage.new_run_reader(qid);
                    it.seek_to_first();
                    let item = it.peek()?;
                    if let Some(item) = item {
                        info!("Found a running entry, {item:?}");
                        self.head = HeadStatus::Known(item);
                        self.reader = Reader::Running(it);
                        break;
                    } else {
                        info!("No running entries");
                        // move to inbox reading
                        self.head = HeadStatus::Unknown;
                        self.reader = Reader::Closed;
                    }
                }
                Reader::New => {
                    // create new inbox reader
                    self.reader = Reader::Closed;
                }
                Reader::Running(ref mut it) => {
                    info!("Advancing to the next running entry");
                    it.advance();
                    let item = it.peek()?;
                    if let Some(item) = item {
                        info!("Found more running entries");
                        self.head = HeadStatus::Known(item);
                        break;
                    } else {
                        info!("Ran out of running entries");
                        // move to inbox reading
                        self.head = HeadStatus::Unknown;
                        self.reader = Reader::Closed;
                    }
                }
                Reader::Inbox(ref mut it) => {
                    info!("Advancing to the next inbox entry");
                    it.advance();
                    let item = it.peek()?;
                    if let Some(item) = item {
                        if self.unconfirmed_assignments.contains(&item.unique_hash()) {
                            info!("skipping over an unconfirmed assignment (inbox)");
                            continue;
                        }
                        info!("Found inbox entry {item:?}");
                        self.head = HeadStatus::Known(item);
                        break;
                    } else {
                        info!("Ran out of inbox entries");
                        // we are done reading inbox
                        self.head = HeadStatus::Empty;
                        self.reader = Reader::Closed;
                        break;
                    }
                }
                Reader::Closed => {
                    match self.head {
                        HeadStatus::Unknown => {
                            info!("creating inbox reader");
                            let mut it = storage.new_inbox_reader(qid);
                            it.seek_to_first();
                            let item = it.peek()?;
                            self.reader = Reader::Inbox(it);
                            if let Some(item) = item {
                                if self.unconfirmed_assignments.contains(&item.unique_hash()) {
                                    info!(
                                        "[headstatus=unknown] skipping over an unconfirmed assignment (inbox)"
                                    );
                                    continue;
                                }
                                info!("Found inbox entry {item:?}");
                                self.head = HeadStatus::Known(item);
                                break;
                            } else {
                                info!("Ran out of inbox entries");
                                self.head = HeadStatus::Empty;
                                self.reader = Reader::Closed;
                            }
                        }
                        HeadStatus::Known(ref item) => {
                            // seek to known head first, then advance.
                            let mut it = storage.new_inbox_reader(qid);
                            it.seek_after(qid, item);
                            let item = it.peek()?;
                            self.reader = Reader::Inbox(it);
                            if let Some(item) = item {
                                if self.unconfirmed_assignments.contains(&item.unique_hash()) {
                                    continue;
                                }
                                self.head = HeadStatus::Known(item);
                                break;
                            } else {
                                self.head = HeadStatus::Empty;
                                self.reader = Reader::Closed;
                            }
                        }
                        HeadStatus::Empty => {
                            // do nothing.
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn check_eligibility(
        &mut self,
        qid: &VQueueId,
        storage: &S,
        now: UniqueTimestamp,
        meta: &VQueueMeta,
        config: &VQueueConfig,
    ) -> Result<Eligibility, StorageError> {
        // todo: this is where more checks for eligibility should happen
        let has_ready_head = match self.peek(storage, qid, meta)? {
            QueueItem::Running(_) => true,
            QueueItem::Inboxed(item) => match item.visible_at() {
                VisibleAt::Now => true,
                VisibleAt::At(ts) if now >= ts => true,
                VisibleAt::At(ts) => {
                    return Ok(Eligibility::EligibleAt(ts));
                }
            },
            QueueItem::None => return Ok(Eligibility::NotEligible),
        };

        if has_ready_head && self.has_available_tokens(meta, config) {
            Ok(Eligibility::EligibleNow)
        } else {
            Ok(Eligibility::NotEligible)
        }
    }

    pub fn num_ready(&self, meta: &VQueueMeta) -> u32 {
        // ready are items we can ship.
        meta.total_waiting() - self.unconfirmed_assignments.len() as u32
    }

    fn is_next_due(&self, now: UniqueTimestamp) -> bool {
        self.next_visible_at
            .is_none_or(|next_visible_ts| next_visible_ts <= now)
    }

    pub fn has_available_tokens(&self, meta: &VQueueMeta, config: &VQueueConfig) -> bool {
        config
            .concurrency()
            .is_none_or(|limit| meta.tokens_used() < limit.get())
    }

    /// The number of available concurrency tokens left in the queue
    /// None if unbounded (infinite concurrency)
    fn available_tokens(&self, meta: &VQueueMeta, config: &VQueueConfig) -> Option<u32> {
        config
            .concurrency()
            .map(|l| l.get().saturating_sub(meta.tokens_used()))
    }

    pub fn notify_assignment_confirmed(&mut self, item: &S::Item) -> bool {
        self.unconfirmed_assignments.remove(&item.unique_hash())
    }

    pub fn notify_assignment_rejected(&mut self, item_hash: u64) -> bool {
        self.unconfirmed_assignments.remove(&item_hash)
    }

    pub fn notify_enqueued(&mut self, item: &S::Item) {
        match (&self.head, &self.reader) {
            // we are only unknown if we are new and didn't read the running list yet,
            // we might also be un a limbo state if advance() failed.
            (_, Reader::New | Reader::Running(_)) => { /* do nothing */ }
            (HeadStatus::Unknown, _) => { /* do nothing */ }
            (HeadStatus::Empty, _) => {
                self.reader = Reader::Closed;
                self.unconfirmed_assignments.remove(&item.unique_hash());
                self.head = HeadStatus::Known(item.clone());
            }
            (HeadStatus::Known(current), Reader::Inbox(_) | Reader::Closed) => {
                self.unconfirmed_assignments.remove(&item.unique_hash());
                if item < current {
                    self.head = HeadStatus::Known(item.clone());
                    // Ensure that next advance would re-seek to the newly added item
                    self.reader = Reader::Closed;
                }
            }
        }
    }
}
