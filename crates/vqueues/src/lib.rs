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

mod cache;
mod error;
pub mod inbox;
pub mod scheduler;
mod vqueue_config;

pub use cache::{VQueues, VQueuesCache};
pub use error::StorageError;
pub use inbox::VQueuesInbox;
use restate_types::clock::UniqueTimestamp;
pub use scheduler::SchedulerService;

#[derive(Clone, PartialEq, Eq, derive_more::From)]
pub enum VQueueEvent<Item> {
    Inbox(self::inbox::InboxEvent<Item>),
    Meta { qid: VQueueId, at: UniqueTimestamp },
}
