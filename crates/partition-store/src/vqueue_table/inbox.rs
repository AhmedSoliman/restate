// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use restate_storage_api::vqueue_table::{EntryCard, EntryId, EntryKind, Stage, VisibleAt};
use restate_types::clock::UniqueTimestamp;
use restate_types::identifiers::PartitionKey;
use restate_types::vqueue::{EffectivePriority, QueueInstance, QueueParent};

use crate::TableKind::VQueue;
use crate::keys::{KeyKind, TableKey, define_table_key};

// 'qi' | PKEY | QID | STAGE | VISIBLE_AT | PRIORITY | LSN | TTAG | ENTRY_ID
// 51 bytes.
define_table_key!(
    VQueue,
    KeyKind::VQueueInbox,
    InboxKey(
        partition_key: PartitionKey,
        parent: QueueParent,
        instance: QueueInstance,
        stage: Stage,
        visible_at: VisibleAt,
        priority: EffectivePriority,
        enqueued_at: UniqueTimestamp,
        kind: EntryKind,
        id: EntryId,
    )
);

static_assertions::const_assert_eq!(InboxKey::serialized_length_fixed(), 51);

impl InboxKey {
    pub const fn serialized_length_fixed() -> usize {
        KeyKind::SERIALIZED_LENGTH
            + std::mem::size_of::<PartitionKey>()
            // vq parent
            + std::mem::size_of::<u16>()
            // vq instance
            + std::mem::size_of::<u32>()
            // stage
            + std::mem::size_of::<u8>()
            // visible at
            + std::mem::size_of::<u64>()
            // priority
            + std::mem::size_of::<u8>()
            // enqueued_at
            + std::mem::size_of::<UniqueTimestamp>()
            // entry kind
            + std::mem::size_of::<u8>()
            // entry id
            + std::mem::size_of::<[u8; 16]>()
    }

    pub const fn by_stage_prefix_len() -> usize {
        KeyKind::SERIALIZED_LENGTH
            + std::mem::size_of::<PartitionKey>()
            // vq parent
            + std::mem::size_of::<u16>()
            // vq instance
            + std::mem::size_of::<u32>()
            // stage
            + std::mem::size_of::<u8>()
    }

    #[inline]
    pub fn to_bytes(&self) -> [u8; Self::serialized_length_fixed()] {
        let mut buf = [0u8; Self::serialized_length_fixed()];
        self.serialize_to(&mut buf.as_mut());
        buf
    }
}

impl From<InboxKey> for EntryCard {
    #[inline(always)]
    fn from(value: InboxKey) -> Self {
        let InboxKey {
            visible_at,
            priority,
            enqueued_at,
            kind,
            id,
            ..
        } = value;
        Self {
            visible_at,
            priority,
            enqueued_at,
            kind,
            id,
        }
    }
}

// 'qa' | PKEY | QID
define_table_key!(
    VQueue,
    KeyKind::VQueueActive,
    ActiveKey(
        partition_key: PartitionKey,
        parent: QueueParent,
        instance: QueueInstance,
    )
);

static_assertions::const_assert_eq!(ActiveKey::serialized_length_fixed(), 16);

impl ActiveKey {
    pub const fn serialized_length_fixed() -> usize {
        KeyKind::SERIALIZED_LENGTH
            + std::mem::size_of::<PartitionKey>()
            + std::mem::size_of::<QueueParent>()
            + std::mem::size_of::<QueueInstance>()
    }

    pub const fn by_partition_prefix_len() -> usize {
        KeyKind::SERIALIZED_LENGTH + std::mem::size_of::<PartitionKey>()
    }
}
