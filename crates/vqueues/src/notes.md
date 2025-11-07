I guess what we need to define is, when do we consider an item "ready". An item is ready when
ALL of the following is true:
- The item is

Look:
a queue is ready when it has items we can run.
an item can run when ALL is true:
- it's run time is due. (now >= run_ts)
- if next item is due, we schedule a timer to wake ourselves up.

on startup, the queue is not eligible, *but* it's not empty. so we need to check if it has items
that can be moved to ready or not.


When to do into eligible.
- ready > 0
When to go out of eligible.
- ready = 0


When to go into ready?
- when slots are available in ready to run. hmm, not what we originally designed. It was that a
we are ready when we are only waiting for a slot but now we. does ready mean that it acquired
the slot already? and waiting for capacity to run?


if true, then on suspension contiunation, we can't move it to ready unless we have a slot. so we
move it to "inbox"? That's wrong because ready can be way too big. we'll need to consume
everything in ready before we resume this one. So, we need to move to ready immediately.

Perhaps we should have more granular states:
- pending
- ready list (waiting capacity, logical concurrency token and invoker+deployment capacity)
  -- eligible (can run but waiting logical concurrency tokens) (resumed, due to run)
  -- runnable (waiting deployment capacity)

Note that token hand off will happen after the item is completed or suspended (state machine
transition). Same, when acquiring a concurrency token, this can happen when anything deems an
invocation runnable.


WE WILL VIOLATE THE THROTTLING IF WE STAGE INVOCATIONS. NOTE,

Ok, what we know.

ACTION ITEMS:
 QID SHOULD BE (QUEUE_CONFIG_ID, QUEUE_INSTANCE_ID) so we can do scan per queue service. MOHEM
- TS in the invocation list is necessary. Future timestamp for scheduled calls.
- scheduler only needs the list of eligible queues to look at.
- Eligible queues may be scheduled in the future (will be eligible based on the scheduled time
of the next item). add run_ts and/or visible_ts to eligibility queue.
- Use run_ts for ordering. Assume future HLC to ensure monotonicity. Check if monotonicity is
broken by keeping the last enqueue_ts in vqueue_meta which we do.

- When adding/removing item from the queue, we update the eligible queues (in memory) and also
on disk. The updates include:
   - Next item can run (due)
   - if queue is not eligible, make eligible immediately (use timestamp of the record) + notify
   the in-memory queue.
   -  if the queue is already eligible, just notify the in-memory queue with the length.
   - if the queue is eligible in the future (how do we know???) We know from vqueue_meta's
     next_run_ts.
     Perhaps this should be merged with previous item. We make it eligible immediately by
     removing it from the eligibility queue and re-inserting with a new timestamp. Then notify.
     ** If we want to correctly represent it **, we need to find its existing eligibility
     timestamp and delete + insert. HOW? what is the old timestamp, (1) it's in vqueue_meta
     potentially. must query disk or PP cache, can't use the scheduler.

- Items can be "running" when we send to invoker.
- ready_list == queued_list. Remove the notion of ready.
- We tell the state machine that the item is running when we choose to run it.

# key design
QID ( PKEY, Q_SRC_ID, Q_INSTANCE)
Q_SRC_ID identifies the configuration used for this queue.
Q_INSTANCE identifies the limit-key or the the concrete name of the queue.

vqueue_meta | PKEY | QID -> VQueueMeta
-- We move things from inbox to running when items are picked up and moved to the invoker for
execution.
i_inbox | PKEY | QID | RUN_AT | PRIORITY | LSN | TTAG | ENTRY_ID
 -> shipped to invoker, after acquiring capacity slot.
i_running | PKEY | QID | RUN_AT | PRIORITY | LSN | TTAG | ENTRY_ID
 -> paused or suspended. on resumption, we put back on inbox, use run_at that's immediate.
i_parked | PKEY | QID | PRIORITY | LSN | TTAG | ENTRY_ID -> {status}
// see completed by queue source ordered by recently completed first.
i_completed | PKEY | Q_SRC_ID | COMPLETED_AT_INVERTED | COMPLETION_LSN | Q_INSTANCE | TTAG | ENTRY_ID

which entries are holding tokens.
tokens | PKEY | QID | TTAG | ENTRY_ID -> <status>

--> need to know which vqueues are eligible for my partition id
--> only implemented if needed, currently, keep it in memory.
eligible_vqueue PARTITION_ID | VISIBLE_AT | FULL_QID
--> VQueues that may become eligible. 
active_vqueue PKEY | QID

// park empty vqueue_meta in there for garbage collection either immediately or after some time.
empty_vqueue | PKEY | QID

source of truth. Something to see all items in the vqueue (modulo completed/failed?)
ordered by their run_at.
--> needs more thought.
vqueue_items | PKEY | QID | RUN_AT | LSN | TYPE_TAG | ENTRY_ID. Just the list of ids in the queue.
PRIORITY = 0 is the highest priority.

we can't establish a priority
if I have two calls on one workflow, how can I establish priority without starvation?
two options:
- either we treat different priorities as different queues feeding into a service
- or we ditch starvation avoidance and just build a normal priority queue.
- maybe a queue can have a priority. I like that so much. this impact its quanta.

queue is designed in a way that first (oldest) item is the next to crunch. If we run now (no
schedule, we set run_ts = 0?)

RUN_TS = NOW (ts of the record, possibly)
RUN_TS (higher)
RUN_TS (much higher)

QUEUE | PKEY | QID | RUN_TS | PRIORITY | LSN | TTAG | ID
 - on schedule expiration, we remove this item by point query.
 - when

READY.
note that run_ts is relatively related to lsn. except that for scheduled in future, lsn is
small, and run_ts is large. This is useful in case when we resume suspended. We want to give
priority to the invocation that was created first, not the one that was scheduled sooner to
resume.

NOTE: DO NOT MOVE ITEMS FROM RUNNING TO INBOX ON LEADERSHIP CHANGE because we cannot let go of
concurrency token for ongoing invocations. This breaks the order and locking semantics.

QUESTION 1: How do we know which invocations are holding concurrency tokens if some are
suspended?
An invocation lives on a vqueue, vqueue should tell us which entries hold concurrency tokens.
running items (easy and efficient to count) + _some_ parked, but how to know which ones assuming
we have a mixture of things. different key?
vqueue_tokens | PKEY | QID | PRIORITY | LSN | TYPE_TAG | ENTRY_ID -> <status>

when parked, how do we unpark. we need to find it. by everything which we should be able to get
directly from the invocation (status) or a new (invocation) table.

QUESTION 2: Do we have items on the queue that don't need to acquire concurrency token?
If no, we can't have exclusive and shared handlers on the same vqueue.
  - if this is the case, exclusive and shared handlers will land on different queues
  - if that's the case, do we ever need to establish an order between them?
    - send obj1.something(); // exclusive.
    - send obj2.something_else() // shared.

If yes, we can have exclusive and shared handlers on the same vqueue.


# Execution Strategy
Let's walk through the invocation lifecycle.

we are starting up, we need to establish the state. the state/cache is what the follower will use to 
to make its life easier.

We think in two contexts:
- the follower context
- the leader context

## Follower context
The follower strictly follows the state machine. An optimization is to also maintain
an in-memory hot cache of configs, vqueue-meta.

We update vqueue-meta in two ways:
- We send an action as a result of applying a command to an actuator. NOTE: we cannot
use this mechanism to update the vqueue-meta cache since actions are batched and we will
not observe the latest state between actions. In other words, we either cache independently
or rely on memtables to be our cache.

In a world without cache. We'd get the latest vqueue-meta every time. via get_vqueue and we'd need to figure out the vqueue id from the input somehow.
Then, we'd make a decision based on the state of the vqueue-meta and the conditions of the request (bounds, etc.)



## Leader context

Notes on rate limiting. The idea is to use TAT from the last_started to decide when the vqueue will be eligible. The trouble here
is that we won't be able to put TAT as the timestamp in vqueue_eligible because it will change on every enqueue/start/etc.
Maybe we can do that, or maybe not. Unsure. Let's not do that.

Ah, I see. The list of eligible queues (eligible_vqueues) will be a nightmare to maintain with TAT. Unless we do it in memory only. I want
to prevent a full scan of all vqueues on leadership change. 

Every time we change the eligibility of a vqueue, we need to delete the old and add the new. To do that, we need to know the previous visible_at
value. That value is the old `next_run_ts` I suppose. The new value is the new next_run_ts.

Action Item: Do that as an optimization.

Maintenance of next_run_ts.
next_run_ts is the nearest time at which the vqueue will be eligible. We should call it eligibility_ts.
For something like a vqueue with throttling. That would cause us to change this value way too frequently.


We could also split the vqueues into two, active and inactive. Active vqueue are the ones that have items in general. I like that instead of eligible_vqueus.




# Latest thinking
- VQueueMeta is synchronized with the scheduler via actions.
- Admission happens _prior_ to writing the invoke request to bifrost, for that, we use the leader's state
  vqueue view to check for capacity and such.
- We don't reject when applying bifrost commands. We just respect them. 
- We are not sure if we'll need to query vqueues/meta directly from the RSM, at the moment, we assume that we don't.
  and that all operations will be done via merge operators or straight up PUT/DELETE without reads.
- When scheduler issues run(). it returns ActionEffect to state machine. The state machine will write those run commands   
  and as such, those run commands will not be validated at replay.
- When scheduler return run (action effect), it'll need to remember which items were given out (unconfirmed assignments)
  and potentially, when we apply the actioneffect, we _also_ send the command to the invoker along the write to bifrost, 
  albeit if the invoker assumes that the invocation status must he already "running" then we can't do that. We'll have to let
  the state machine apply the command and ship the result back to the invoker to start.

- The invoker deals with "running" invocations, We'll need a mux reader from vqueues to ship those running invocations on
  startup, then we switch into realtime delivery mode. We see a run, we dispatch it immediately without segmented buf.
- How do we confirm assignments? When RSM apply the run(), it emits an Action. The Action will confirm the run. The run *must*
  point to an unconfirmed assignment, otherwise, who was responsible for this run? (given that we'd only write new runs after
  we become leader). 
- Look at scheduler's section for more details on how the scheduler will handle capacity of invoker.
- Maintain the list of empty vqueues under vqueues_empty to aid with recovery and active vqueues should be in (active_vqueue PKEY | QID)
- Don't track eligible_vqueues in db. Just in memory (unless I find good reason to not do that)


Important notes:
- When transitioning from parked -> inbox. If the item holds a token, we *must* place it back on the inbox queue with P0.
  We might want to consider storing the original priority somewhere else (we probably will anyway) since this priority
  is the "Effective" priority and is not the originally requested one. Within a single vqueue, we stricly prioritize resuming
  calls based on their original enqueue LSN/time. (older(born) run first)
- The scheduler can look at the vqueue by balancing priorities giving each priority a limited number of runs before moving 
  to the next priority. However, it's CRITICALLY IMPORTANT that the scheduler looks at priorities >P0 if and only if P0 is empty. 
- VISIBLE_AT is set to 0 when the item is meant to start immediately, and to the scheduled time if its scheduled in the future. This DOES NOT
  include egress throttling TAT. Instead, TAT is determined by the scheduler based on the last dequeue/completed or both.k


Side channel:
- Transitioning into leader. When we transition into leader, the scheduler will need to _first_ drain the list of running before
it allows new runs to start. How does it know that it has finished draining?
- It doesn't immediately ship everything, instead, it should still respect the invoker's capacity and ship slowly.
- Once run queue is drained (we advanced until we hit the end of all vqueues).
  ** REMINDER ** \>
- We should probably name the run -> ready. And leave running/backing-off to be overlayed by the invoker's state to avoid confusion.
  ** REMINDER ** ^


/per queue. (no completed, on complete, we delete)
S = [I(inbox), R(run), P(park)] 
inbox | PKEY | QID | STAGE | RUN_AT | PRIORITY | LSN | TTAG | ENTRY_ID

// see completed by queue source ordered by recently completed first.
i_completed | PKEY | Q_SRC_ID | COMPLETED_AT_INVERTED | COMPLETION_LSN | Q_INSTANCE | TTAG | ENTRY_ID


ALL ITEMS
--> needs more thought.
vqueue_items | PKEY | QID | RUN_AT | LSN | TYPE_TAG | ENTRY_ID. Just the list of ids in the queue.
PRIORITY = 0 is the highest priority.


// aggregation per queue-src-id (potentially, a handler, a virtual object, workflow, or a user-queue)
// PKEY here is the PKEY of the writer (of the queue instance). as in, the same Q_SRC_ID can live under multiple partition keys
// this means that this aggregation needs to be commutative as in order to get the real aggregation, we need to read across all keys
// or we can aggregate by partition-id to reduce cardinality. Still, that won't change the fact that this 
// will need aggregation across partitions, but that should be obvious anyway.

q_agg | PKEY | Q_SRC_ID -> {agg queue-src stats}

stats of vqueue instances should live in vqueue_meta.

// Thinking out out loud hhere, what do we need to read from the running queue?
// - We need to know all vqueues that have running entries that's interesting. Is this something
// we can get from the cache?
// - We should be able to ship records according to the capacity as well. This is pending a design
// and we should have some API contract for it. For instance, something like, on the front of each
// queue.
//
//
// other notes:
// - When reading records from a queue, we are allowed to dequeue records from the head out of
// order for the window of available token capacity. For example, if we have a queue with
// concurrency 3 and we have the 3 available, we can dequeue the head record, or the one after it.
//
// That's great but how to do that for unlimited concurrency? We enforce a maximum read-ahead. For
// instance 10 records. For each of those records, we need to know the service it's calling.
// We also need to know if it pins a certain deployment.
//
// So, we match two things:
// - If the vqueue can dequeue due to rate limits, and it has items.
// - We scan its entries up to min(available_tokens, 10).
// - Our capacity is a map <service, number>, but how do we address the pinned deployment?
// - If an invocation needs svc1 on dp1. We need to know if dp1 has capacity.
// - This means, we should have an API to ask for capacity. Get tokens(service) at which the
// invoker would allocate a token for the deployment (active/latest) regardless of the service.
//
//
// Okay, now, if the invoker doesn't have capacity and we skipped this scheduling round, how
// do we avoid repolling the invoker for the same request again? We need a way to know that
// the invoker's capacity's situation has changed. The invoker might have capacity for something
// else, so we need a semaphore or waker scoped to this request. I ask for a request, you give
// me a oneshot that I wait for if no capacity is available.
//
// Invoker puts the request in the queue, goes through the queue when it has capacity, finds the
// item that matches the request. signals it and sends it a sempahore token to use.
//
// This means that my assignments should have a semaphore token (a number or something), this token
// is dropped when/if the assignment is rejected.
//
// The bottom line here is that we need a way to ask for semaphore tokens based on ServiceName
// (id interning in the future), or deployment id. For that, we know that for every item on the
// head of the queue.
//
//
// Out of curiosity, what if we want to pipeline requests over to the invoker. That's going to be
// almost impossible without the scheduler allowing more than concurrency in and handing out
// invocations in order. Wait, isn't this equivalent to sending X requests (concurrently) to the
// invoker on the same deployment, NO. Because we need some ordering guarantees between them.
//
// Out of curiosity 2, what if we need to do batching? Batching can happen at the scheduler level.
// For queues that require this, we disable the read-ahead thing, we strictly adhere to the order
// and we ship new command to start them as a group. Instead, we design it differently. At
// ingestion time, we try to find the last new entry (never started) and mutate it by mutating its
// input. Then we return the same invocation id. In that case (2) we need to spot the newest (new)
// which would be pretty hard given we mux the inbox for new and waking up on the same stage.
//
// Does that mean we should separate the stages? Let's thing about it.
// - W (for waking up), this is a special stage (or sub-stage?) how does that impact the
// scheduler's iterator.
//
// The iterator needs to find the oldest entry that's ready to run (simple). first item at stage.
// is already what we need. With priorities, we need to find P0 first. This happens naturally and
// magically.
// g/i (g before i) for wakeups, i for V, W
// capital I for "wake-ups" and small `i` for new. they are not consecutive.
// r running
// p paused
//  QID | I | 0    | P0 | LSN=10
//      | I | 0    | P1 | LSN=5 // older but lower priority
//      | I | 500  | P1 | LSN=2 // older but lower priority, unfortunately after LSN=5 because its
//      visible time. This works if we want to lower the priority of certain wake ups. Delta from
//      enqueue time instead of absolute time? (lsn+delta). figure out the bound, time < now.
//
// - ACTION ITEMS:
//   - Add ServiceName (or id) and/or deployment id to the item's value in inbox.
//   - Design the API to ask for a semaphore either immediately.
//   - Scheduler keeps track of the semaphore it has cached.
//   - Consider removing the visible_at field from the parked stage. As in, make the stage
//   be a different key.
