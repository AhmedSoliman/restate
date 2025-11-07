// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use restate_invoker_api::InvokeInputJournal;
use restate_storage_api::invocation_status_table::InvocationStatus;
use restate_types::identifiers::InvocationId;

use crate::debug_if_leader;
use crate::partition::state_machine::{Action, CommandHandler, Error, StateMachineApplyContext};

pub struct ResumeInvocationCommand<'e> {
    pub invocation_id: InvocationId,
    pub invocation_status: &'e mut InvocationStatus,
}

impl<'e, 'ctx: 'e, 's: 'ctx, S> CommandHandler<&'ctx mut StateMachineApplyContext<'s, S>>
    for ResumeInvocationCommand<'e>
{
    async fn apply(self, ctx: &'ctx mut StateMachineApplyContext<'s, S>) -> Result<(), Error> {
        let Some(metadata) = self.invocation_status.get_invocation_metadata_mut() else {
            return Ok(());
        };
        // Assignments work?
        //
        // The issue here is if both are mutating the vqueues view in memory. We will have
        // mismatching view because the scheduler might take decision and apply the change over
        // VQueue meta in a different order than the state machine.
        //
        // Example:
        // - Scheduler has vqueue meta.
        // - Scheduler chooses queue A. picked and assigns concurrency tokens for invocation A.
        // - We remove invocation (advance) and we update vqueue meta.
        // - We update vqueue by applying a Run() action. The run action will measure different
        // latency, but perhaps that's kind of okay (it can match if we send the timestamp along
        // the message and didn't rely on bifrost's timestamp)
        // - let's say that the scheduler is the only entity that transition items to "run".
        // - state machine on replaying the run action, will send the merge operation to its own
        // key (no read needed).
        // - Admission tests vqueue meta which is shared with scheduler. Let's say that scheduler
        // didn't know that an item has ended yet, although it can happen if invoker effects go
        // through it.
        //
        // apply -> [VQUEUE CACHE] <- invoker
        // [RSM] -> [Scheduler] -> [Invoker]
        // if we allow the vqueue cache to be mutated by the invoker/scheduler, we _must_ throw it
        // away if we switch to follower. (that's okay)
        //
        // Order of operations from invoker can be different from what the RSM is observing.
        // end will impact me.
        //
        // Run is the only thing I need to ignore from RSM. unless we are replying which shouldn't
        // happen at all. We will first send all in-flight runs to invoker on start. Then we'll be
        // in real-time
        let current_invocation_epoch = metadata.current_invocation_epoch;

        debug_if_leader!(
            ctx.is_leader,
            restate.journal.length = metadata.journal_metadata.length,
            "Effect: Resume service"
        );
        let invocation_target = metadata.invocation_target.clone();

        metadata.timestamps.update(ctx.record_created_at);
        *self.invocation_status = InvocationStatus::Invoked(metadata.clone());

        ctx.action_collector.push(Action::Invoke {
            invocation_id: self.invocation_id,
            invocation_epoch: current_invocation_epoch,
            invocation_target,
            invoke_input_journal: InvokeInputJournal::NoCachedJournal,
        });

        Ok(())
    }
}
