// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

pub mod metadata;
mod store;
mod tables;
mod vqueue_inbox;

use std::hash::Hash;

use bytes::{Buf, BufMut};

use restate_types::clock::UniqueTimestamp;
use restate_types::time::MillisSinceEpoch;
use restate_types::vqueue::{EffectivePriority, UserPriority};

pub use store::*;
pub use tables::*;
pub use vqueue_inbox::*;

use crate::StorageError;

thread_local! {
    static HASHER: ahash::RandomState = const { ahash::RandomState::with_seeds(1232134512, 14, 82334, 988889) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, strum::FromRepr)]
#[repr(u8)]
pub enum EntryKind {
    Unknown = 0,
    Invocation = 1,
    StateMutation = 2,
}

// Using u128 would have added an extra unnecessary 8 bytes to due to alignment
// requirements (u128 is 0x10 aligned and it forces the struct to be 0x10 aligned)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId([u8; 16]);

impl EntryId {
    pub const fn new(id: [u8; 16]) -> Self {
        Self(id)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VisibleAt {
    Now,
    At(UniqueTimestamp),
}

impl VisibleAt {
    pub fn from_unix_millis(millis: MillisSinceEpoch) -> Self {
        VisibleAt::At(UniqueTimestamp::from_unix_millis(millis).unwrap())
    }
    pub fn from_raw(raw: u64) -> Self {
        if raw == 0 {
            return VisibleAt::Now;
        }
        VisibleAt::At(UniqueTimestamp::try_from(raw).unwrap())
    }

    pub fn as_u64(&self) -> u64 {
        match self {
            VisibleAt::Now => 0,
            VisibleAt::At(ts) => ts.as_u64(),
        }
    }

    pub fn is_visible(&self, now: UniqueTimestamp) -> bool {
        match self {
            VisibleAt::Now => true,
            VisibleAt::At(ts) => *ts <= now,
        }
    }
}

impl From<Option<MillisSinceEpoch>> for VisibleAt {
    fn from(value: Option<MillisSinceEpoch>) -> Self {
        value.map_or(VisibleAt::Now, VisibleAt::from_unix_millis)
    }
}

impl PartialEq<UniqueTimestamp> for VisibleAt {
    fn eq(&self, other: &UniqueTimestamp) -> bool {
        match self {
            VisibleAt::Now => false,
            VisibleAt::At(ts) => ts == other,
        }
    }
}

impl PartialOrd<UniqueTimestamp> for VisibleAt {
    fn partial_cmp(&self, other: &UniqueTimestamp) -> Option<std::cmp::Ordering> {
        match self {
            VisibleAt::Now => None,
            VisibleAt::At(ts) => ts.partial_cmp(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryCard {
    pub visible_at: VisibleAt,
    pub priority: EffectivePriority,
    /// The unique timestamp of the initial enqueue (creation) of the entry.
    pub enqueued_at: UniqueTimestamp,
    pub kind: EntryKind,
    pub id: EntryId,
}

impl EntryCard {
    pub const fn serialized_length() -> usize {
        // visible at
        std::mem::size_of::<u64>()
        // priority
        + std::mem::size_of::<u8>()
        // enqueued_at
        + std::mem::size_of::<UniqueTimestamp>()
        // entry kind
        + std::mem::size_of::<u8>()
        // entry id
        + std::mem::size_of::<[u8; 16]>()
    }

    #[inline(always)]
    pub fn unique_hash(&self) -> u64 {
        HASHER.with(|hasher| hasher.hash_one(self))
    }

    pub fn new(
        visible_at: VisibleAt,
        priority: UserPriority,
        enqueued_at: UniqueTimestamp,
        kind: EntryKind,
        id: EntryId,
    ) -> Self {
        Self {
            visible_at,
            priority: EffectivePriority::from(priority),
            enqueued_at,
            kind,
            id,
        }
    }

    pub fn from_raw(
        visible_at: VisibleAt,
        priority: EffectivePriority,
        enqueued_at: UniqueTimestamp,
        kind: EntryKind,
        id: EntryId,
    ) -> Self {
        Self {
            visible_at,
            priority,
            enqueued_at,
            kind,
            id,
        }
    }

    pub fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u64(self.visible_at.as_u64());
        target.put_u8(self.priority as u8);
        target.put_u64(self.enqueued_at.as_u64());
        target.put_u8(self.kind as u8);
        target.put_slice(&self.id.0);
    }

    pub fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        if source.remaining() < Self::serialized_length() {
            return Err(StorageError::Generic(anyhow::anyhow!(
                "Not enough bytes to decode an EntryCard"
            )));
        }

        let visible_at = VisibleAt::from_raw(source.get_u64());
        let p = source.get_u8();
        let priority = EffectivePriority::from_repr(p).ok_or_else(|| {
            StorageError::Conversion(anyhow::anyhow!("Wrong value for EffectivePriority: {p}"))
        })?;
        let enqueued_at = UniqueTimestamp::try_from(source.get_u64())
            .map_err(|e| StorageError::Conversion(e.into()))?;
        let k = source.get_u8();
        let kind = EntryKind::from_repr(k).ok_or_else(|| {
            StorageError::Generic(anyhow::anyhow!("Wrong value for EntryKind: {k}"))
        })?;

        let mut buf = [0u8; 16];
        source.copy_to_slice(&mut buf);
        let entry_id = EntryId::from_bytes(buf);

        Ok(Self {
            visible_at,
            priority,
            enqueued_at,
            kind,
            id: entry_id,
        })
    }
}
