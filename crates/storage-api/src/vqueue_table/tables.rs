// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use restate_types::vqueue::VQueueId;

use super::{EntryCard, InboxEntry};
use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::FromRepr)]
#[repr(u8)]
pub enum Stage {
    Unknown = 0,
    Inbox = b'i',
    Run = b'r',
    Park = b'p',
}

pub trait WriteVQueueTable {
    fn update_vqueue(&mut self, qid: &VQueueId, updates: &super::metadata::VQueueMetaUpdates);
    fn put_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        card: EntryCard,
        entry: &InboxEntry,
    );
    fn delete_inbox_entry(&mut self, qid: &VQueueId, stage: Stage, card: EntryCard);
    fn pop_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        entry: EntryCard,
    ) -> impl Future<Output = Result<Option<InboxEntry>>> + Send;
    // vqueue-level optimizations
    fn mark_queue_as_active(&mut self, qid: &VQueueId);
    fn mark_queue_as_empty(&mut self, qid: &VQueueId);
}

pub trait ReadVQueueTable {
    fn get_vqueue(
        &mut self,
        qid: &VQueueId,
    ) -> impl Future<Output = Result<Option<super::metadata::VQueueMeta>>> + Send;

    fn get_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        card: EntryCard,
    ) -> impl Future<Output = Result<Option<InboxEntry>>> + Send;
}

pub trait ScanVQueueTable {
    fn scan_active_vqueues(
        &self,
        on_item: impl FnMut(VQueueId, super::metadata::VQueueMeta),
    ) -> Result<()>;
}
