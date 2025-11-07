// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use std::num::NonZeroU32;

use hashbrown::HashMap;

use restate_types::rate::Rate;
use restate_types::vqueue::QueueParent;

static UNLIMITED: VQueueConfig = const { VQueueConfig::new() };

#[derive(Default, Clone)]
pub struct ConfigPool {
    vqueues: HashMap<QueueParent, VQueueConfig>,
}

impl ConfigPool {
    #[inline]
    pub fn find(&self, parent: &QueueParent) -> &VQueueConfig {
        self.vqueues.get(parent).unwrap_or(&UNLIMITED)
    }

    #[inline]
    pub fn insert(&mut self, parent: QueueParent, config: VQueueConfig) {
        self.vqueues.insert(parent, config);
    }

    #[inline]
    pub fn get_concurrency_limit(&self, parent: &QueueParent) -> Option<NonZeroU32> {
        self.vqueues.get(parent).map(|c| c.concurrency()).flatten()
    }

    #[inline]
    pub fn get_capacity(&self, parent: &QueueParent) -> Option<NonZeroU32> {
        self.vqueues.get(parent).map(|c| c.capacity()).flatten()
    }

    #[inline]
    pub fn concurrency(&self, parent: &QueueParent) -> Option<NonZeroU32> {
        self.vqueues.get(parent).map(|c| c.concurrency()).flatten()
    }

    #[inline]
    pub fn capacity(&self, parent: &QueueParent) -> Option<NonZeroU32> {
        self.vqueues.get(parent).map(|c| c.capacity()).flatten()
    }

    #[inline]
    pub fn rate_limit(&self, parent: &QueueParent) -> Option<Rate> {
        self.vqueues.get(parent).map(|c| c.rate_limit()).flatten()
    }

    #[inline]
    pub fn is_paused(&self, parent: &QueueParent) -> bool {
        self.vqueues
            .get(parent)
            .map(|c| c.is_paused())
            .unwrap_or(false)
    }
}

#[derive(Default, Clone)]
pub struct VQueueConfig {
    is_paused: bool,
    concurrency: Option<NonZeroU32>,
    capacity: Option<NonZeroU32>,
    rate_limit: Option<Rate>,
}

impl VQueueConfig {
    pub const fn new() -> Self {
        Self {
            concurrency: None,
            capacity: None,
            rate_limit: None,
            is_paused: false,
        }
    }

    #[inline]
    pub const fn concurrency(&self) -> Option<NonZeroU32> {
        self.concurrency
    }

    #[inline]
    pub const fn capacity(&self) -> Option<NonZeroU32> {
        self.capacity
    }

    #[inline]
    pub const fn rate_limit(&self) -> Option<Rate> {
        self.rate_limit
    }

    #[inline]
    pub const fn is_paused(&self) -> bool {
        self.is_paused
    }
}
