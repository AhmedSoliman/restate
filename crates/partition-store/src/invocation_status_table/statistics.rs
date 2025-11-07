// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

// use restate_storage_api::invocation_status_table::InvocationStatusDiscriminants;

use anyhow::anyhow;
use smallvec::SmallVec;

use crate::keys::{KeyCodec, KeyKind, define_table_key};
use crate::{PaddedPartitionId, TableKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InvocationStatusDiscriminants {
    // Wildcard for any status.
    Any = 0,
    Scheduled = 1,
    // waiting in the queue
    Inboxed = 2,
    // ready
    Invoked = 3,
    // **
    // RUNNING
    // BACKING_OFF (retrying
    // **
    Suspended = 4,
    Paused = 5,
    Killed = 6,
    Completed = 7,
    // MAX = 0xff,
}

impl KeyCodec for InvocationStatusDiscriminants {
    fn encode<B: bytes::BufMut>(&self, target: &mut B) {
        target.put_u8(*self as u8);
    }

    fn decode<B: bytes::Buf>(source: &mut B) -> crate::Result<Self> {
        Ok(match source.get_u8() {
            0 => InvocationStatusDiscriminants::Any,
            1 => InvocationStatusDiscriminants::Scheduled,
            2 => InvocationStatusDiscriminants::Inboxed,
            3 => InvocationStatusDiscriminants::Invoked,
            4 => InvocationStatusDiscriminants::Suspended,
            5 => InvocationStatusDiscriminants::Paused,
            6 => InvocationStatusDiscriminants::Killed,
            7 => InvocationStatusDiscriminants::Completed,
            _ => {
                return Err(restate_storage_api::StorageError::Conversion(anyhow!(
                    "Unknown discriminator for InvocationStatusDiscriminants: '{}'",
                    source.get_u8()
                )));
            }
        })
    }

    fn serialized_length(&self) -> usize {
        1
    }
}

/// Bundles one or more updates to log state. LogState updates are applied via
/// a rocksdb merge operator
#[derive(Debug, Default)]
pub struct InvocationUpdates {
    updates: SmallVec<[InvocationUpdate; 3]>,
}

/// Represents a single update to the log state.
#[derive(Debug)]
enum InvocationUpdate {
    IncrementCounter(u32),
    DecrementCounter(u32),
}

impl InvocationUpdates {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            updates: SmallVec::with_capacity(capacity),
        }
    }

    pub fn update_release_pointer(mut self, release_pointer: LogletOffset) -> Self {
        // update existing release pointer if exists, otherwise, add to the vec.
        for update in &mut self.updates {
            if let InvocationUpdate::ReleasePointer(existing) = update {
                *existing = (*existing).max(release_pointer.into());
                return self;
            }
        }
        self.updates
            .push(LogStateUpdate::ReleasePointer(release_pointer.into()));
        self
    }

    pub fn update_trim_point(mut self, trim_point: LogletOffset) -> Self {
        // update existing release pointer if exists, otherwise, add to the vec.
        for update in &mut self.updates {
            if let InvocationUpdate::TrimPoint(existing) = update {
                *existing = (*existing).max(trim_point.into());
                return self;
            }
        }
        self.updates
            .push(InvocationUpdate::TrimPoint(trim_point.into()));
        self
    }

    pub fn merge(mut self, rhs: InvocationUpdates) -> Self {
        for update in rhs.updates {
            match update {
                InvocationUpdate::ReleasePointer(release_pointer) => {
                    self = self.update_release_pointer(LogletOffset::from(release_pointer));
                }
            }
        }
        self
    }
}

// Per invocation status aggregated statistics
// per partition
define_table_key!(
    TableKind::InvocationStatus,
    KeyKind::InvocationAggregatedStats,
    InvAggregatedStats(partition_id: PaddedPartitionId, status: InvocationStatusDiscriminants)
);

// Alternatively, single key for statistics, the value maps the status to the statistics but this
// will become extremely hot serde path. even with merge operator.
//
// what is the cost?
//
// a single hot key in rocksdb means that
