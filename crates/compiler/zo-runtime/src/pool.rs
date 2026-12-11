//! Multi-scheduler worker pool with work-stealing.
//!
//! A [`Pool`] launches `n` worker OS threads. Each owns
//! a cross-thread `SharedQueue` (Mutex-protected
//! `VecDeque`) that serves two purposes:
//!
//! - **Submission inbox** — [`Pool::spawn`] pushes into
//!   the emptiest worker's queue and wakes it.
//! - **Steal target** — when a worker finds both its
//!   shared queue AND its thread-local scheduler
//!   queue empty, it drains half of a neighbor's
//!   shared queue.
//!
//! A worker loops: shared queue → thread-local queue →
//! steal → park. The thread-local `SchedulerState` from
//! `scheduler.rs` still owns yield / wake / re-queue
//! semantics — a task that yields on worker-N gets
//! re-queued on worker-N's thread-local queue (stays
//! warm for cache locality). Stealing only relocates
//! *newly-spawned* work, not in-flight tasks.
//!
//! This primitive is **opt-in**. The default spawn /
//! await ABI (`zo_task_spawn` in `task.rs`) continues
//! to use a single thread-local scheduler — programs
//! that care about parallelism build a `Pool`
//! explicitly.
//!
//! Synchronization model: no per-task handles in this
//! minimal cut. Callers coordinate completion via their
//! own shared state (atomic counters, channels, etc.)
//! and call [`Pool::shutdown`] once that state says
//! "all work done". Per-task `.join()` is a follow-up.

use crate::scheduler::{self, WakeInbox};
use crate::task::{TaskPtr, ZoTask};

use std::collections::VecDeque;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

// ===== Types =====

/// A worker's shared inbox. `Arc` + `Mutex` over a
/// `VecDeque`. Local ops are uncontended; stealing is
/// the only source of contention.
type SharedQueue = Arc<Mutex<VecDeque<TaskPtr>>>;

/// How long an idle worker sleeps before it looks at the
/// shutdown flag again. Submitted work and tasks woken from other
/// threads end the sleep at once through the worker's wake inbox.
const WORKER_IDLE_WAIT: Duration = Duration::from_millis(5);

/// How long an idle worker sleeps in the selector when a task is
/// parked on a descriptor, in milliseconds. The kernel ends that
/// sleep for a ready descriptor and for nothing else: submitted
/// work and wakes from other threads wait it out, so it is the
/// shortest the selector takes.
const WORKER_IO_WAIT_MS: c_int = 1;

/// Turns of the worker loop between two looks at the selector
/// while there is work to run. A look is a system call, so a busy
/// worker makes one in this many dispatches.
const SELECTOR_POLL_INTERVAL: u32 = 64;

// ===== Public API =====

/// A pool of worker threads running green tasks with
/// work-stealing between workers.
pub struct Pool {
  queues: Arc<Vec<SharedQueue>>,
  /// Each worker's wake inbox. A worker sleeps on its own, so a
  /// signal here is how the pool wakes it for new work or for
  /// shutdown, and a push is how another thread returns a task
  /// that parked on that worker.
  inboxes: Arc<Vec<&'static WakeInbox>>,
  shutdown_flag: Arc<AtomicBool>,
  /// Running count of submitted-but-not-yet-completed
  /// tasks. Bumped on `spawn`, decremented when a task
  /// reaches `Dead` inside `run_one_external`. Users
  /// can poll via [`Pool::pending`] to wait for
  /// quiescence.
  pending: Arc<AtomicUsize>,
  handles: Vec<JoinHandle<()>>,
}

impl Pool {
  /// Start a pool with `n` worker OS threads. Panics if
  /// `n == 0`.
  pub fn new(n: usize) -> Self {
    assert!(n > 0, "Pool::new requires n >= 1");

    let queues: Arc<Vec<SharedQueue>> = Arc::new(
      (0..n)
        .map(|_| Arc::new(Mutex::new(VecDeque::new())))
        .collect(),
    );

    // Leaked like every wake inbox: a wait list may still name
    // one after its worker is gone.
    let inboxes: Arc<Vec<&'static WakeInbox>> = Arc::new(
      (0..n)
        .map(|_| &*Box::leak(Box::new(WakeInbox::new())))
        .collect(),
    );

    scheduler::note_remote_thread();

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let pending = Arc::new(AtomicUsize::new(0));

    let handles: Vec<JoinHandle<()>> = (0..n)
      .map(|my_id| {
        let queues = Arc::clone(&queues);
        let inbox = inboxes[my_id];
        let shutdown = Arc::clone(&shutdown_flag);
        let pending = Arc::clone(&pending);

        thread::spawn(move || {
          worker_main(Worker {
            id: my_id,
            queues,
            inbox,
            shutdown,
            pending,
          })
        })
      })
      .collect();

    Self {
      queues,
      inboxes,
      shutdown_flag,
      pending,
      handles,
    }
  }

  /// Submit a zero-arg task.
  pub fn spawn(&self, callee: extern "C-unwind" fn()) {
    self.enqueue(Box::into_raw(ZoTask::new_green_standalone(callee)));
  }

  /// Submit a 1-arg task. `arg0` is replayed into the
  /// callee by the task shim on first dispatch.
  pub fn spawn_1(&self, callee: extern "C-unwind" fn(u64), arg0: u64) {
    self.enqueue(Box::into_raw(ZoTask::new_green_standalone_1(callee, arg0)));
  }

  /// Submit a 2-arg task.
  pub fn spawn_2(
    &self,
    callee: extern "C-unwind" fn(u64, u64),
    arg0: u64,
    arg1: u64,
  ) {
    self.enqueue(Box::into_raw(ZoTask::new_green_standalone_2(
      callee, arg0, arg1,
    )));
  }

  /// Submit a 3-arg task — the green-task argument ceiling.
  pub fn spawn_3(
    &self,
    callee: extern "C-unwind" fn(u64, u64, u64),
    arg0: u64,
    arg1: u64,
    arg2: u64,
  ) {
    self.enqueue(Box::into_raw(ZoTask::new_green_standalone_3(
      callee, arg0, arg1, arg2,
    )));
  }

  /// Place a freshly-built task on the emptiest worker's
  /// shared queue, bump the pending count, and wake that
  /// worker. Shared by every `spawn*` arity.
  fn enqueue(&self, task: *mut ZoTask) {
    // SAFETY: the task was just built and nothing else holds it.
    unsafe { (*task).pool_owned = true };

    self.pending.fetch_add(1, Ordering::SeqCst);

    let idx = self.emptiest_worker();

    self.queues[idx]
      .lock()
      .expect("pool queue poisoned")
      .push_back(TaskPtr(task));

    self.inboxes[idx].signal();
  }

  /// How many tasks are still in flight (submitted but
  /// not yet Dead). Polling this to zero proves the
  /// pool has quiesced.
  pub fn pending(&self) -> usize {
    self.pending.load(Ordering::SeqCst)
  }

  /// Block the caller until every submitted task has
  /// completed. Spin-polls the pending counter with a
  /// small sleep — adequate for test / bench usage.
  pub fn wait_idle(&self) {
    while self.pending.load(Ordering::SeqCst) > 0 {
      thread::sleep(Duration::from_millis(1));
    }
  }

  /// Stop workers and join them. Any tasks still
  /// queued (never picked up) are reclaimed here so no
  /// `Box<ZoTask>` leaks even if a caller shuts down
  /// without [`wait_idle`](Self::wait_idle)-ing first.
  pub fn shutdown(mut self) {
    self.shutdown_flag.store(true, Ordering::SeqCst);

    for inbox in self.inboxes.iter() {
      inbox.signal();
    }

    for h in self.handles.drain(..) {
      h.join().expect("pool worker joined dirty");
    }

    // Drain any queued-but-never-run tasks and reclaim
    // their stacks. A task still in a queue was never
    // entered, so dropping the Box is sufficient.
    for q in self.queues.iter() {
      for tp in q.lock().expect("pool queue poisoned").drain(..) {
        // SAFETY: task was queued but never run — no
        // waiters, no other references; pool owns the
        // Box exclusively.
        unsafe {
          drop(Box::from_raw(tp.0));
        }
      }
    }
  }

  /// Index of the worker whose shared queue is
  /// shortest. Ties broken by order (first queue wins).
  fn emptiest_worker(&self) -> usize {
    let mut best_idx = 0usize;
    let mut best_len = usize::MAX;

    for (i, q) in self.queues.iter().enumerate() {
      let len = q.lock().expect("pool queue poisoned").len();

      if len < best_len {
        best_len = len;
        best_idx = i;
      }
    }

    best_idx
  }
}

// ===== Worker loop =====

/// What one worker thread runs with.
struct Worker {
  /// Index of this worker's queue in `queues`.
  id: usize,
  /// Every worker's submission queue: this one's to drain, the
  /// others' to steal from.
  queues: Arc<Vec<SharedQueue>>,
  /// This worker's wake inbox.
  inbox: &'static WakeInbox,
  /// Set by `Pool::shutdown`.
  shutdown: Arc<AtomicBool>,
  /// The pool's count of submitted tasks that are not dead yet.
  pending: Arc<AtomicUsize>,
}

fn worker_main(worker: Worker) {
  let Worker {
    id: my_id,
    queues,
    inbox,
    shutdown,
    pending,
  } = worker;
  let n = queues.len();

  // The pool signals this inbox for new work, and a task that
  // parks on this worker names it in its wait-list entry.
  scheduler::with(|s| s.adopt_inbox(inbox));

  let mut turns = 0u32;

  loop {
    if shutdown.load(Ordering::SeqCst) {
      free_local_tasks(&pending);

      return;
    }

    // A task parked on a descriptor is woken by this thread's
    // selector, into this thread's queue. Asking now and then
    // keeps it from starving while the queues stay busy.
    turns = turns.wrapping_add(1);

    if turns.is_multiple_of(SELECTOR_POLL_INTERVAL) {
      scheduler::poll_io_nonblocking();
    }

    // 1. Drain from my own shared queue — newly-spawned
    //    work + anything we stole last round.
    let next = queues[my_id]
      .lock()
      .expect("pool queue poisoned")
      .pop_front();

    if let Some(tp) = next {
      run_task(tp, &pending);
      continue;
    }

    // 2. Drain from the thread-local scheduler — where
    //    yield / channel-wake re-queues this worker's
    //    in-flight tasks, including the ones another thread
    //    woke through the inbox.
    let local = scheduler::with(|s| s.pop_local());

    if let Some(task) = local {
      run_task(TaskPtr(task), &pending);
      continue;
    }

    // 3. Steal half from a neighbor. Round-robin
    //    victim selection keeps the probe cheap.
    if try_steal(my_id, n, &queues) {
      continue;
    }

    // 4. Nothing to do — sleep. Timeout so we still observe
    //    the shutdown flag promptly without anyone signalling
    //    us. With a task parked on a descriptor the sleep is in
    //    the selector, which the kernel ends when bytes arrive:
    //    the inbox would sleep through them.
    if scheduler::poll_io_within(WORKER_IO_WAIT_MS).is_none() {
      inbox.wait(WORKER_IDLE_WAIT);
    }
  }
}

/// Free the pool's tasks that wait in this worker's own queue:
/// the ones that yielded, or were woken, and will not run again
/// now that the worker stops. A task of another owner stays with
/// that owner.
fn free_local_tasks(pending: &Arc<AtomicUsize>) {
  while let Some(task) = scheduler::with(|s| s.pop_local()) {
    // SAFETY: the task came off this worker's queue, so it is
    // live and nothing is running it.
    if !unsafe { (*task).pool_owned } {
      continue;
    }

    pending.fetch_sub(1, Ordering::SeqCst);

    // SAFETY: the pool owns the task and this worker was the
    // only one that could resume it.
    unsafe {
      drop(Box::from_raw(task));
    }
  }
}

/// Drive one task to its next yield/die point.
/// Decrements `pending` once when the task transitions
/// to `Dead`, so external observers can poll for
/// quiescence. Reclaims the task's `Box<ZoTask>` on
/// Dead — fire-and-forget tasks don't leak.
fn run_task(tp: TaskPtr, pending: &Arc<AtomicUsize>) {
  // SAFETY: `tp.0` is a live `*mut ZoTask` pulled off a
  // pool queue. Only this worker holds it until it
  // re-enters the thread-local scheduler's state
  // machine via `run_one_external`.
  let pool_owned = unsafe { (*tp.0).pool_owned };

  unsafe { scheduler::run_one_external(tp.0) };

  // A worker also runs tasks the pool does not own: a pool task
  // may `spawn` children, and one that parks is resumed from this
  // worker's own queue. Those belong to their awaiter, or to the
  // scheduler when detached, which may already have freed the
  // task: `tp.0` must not be read here for them.
  //
  // SAFETY: a pool-owned task is live until this function frees
  // it, so reading `state` is sound once ownership is known.
  let is_dead =
    pool_owned && unsafe { (*tp.0).state == crate::task::TaskState::Dead };

  if is_dead {
    pending.fetch_sub(1, Ordering::SeqCst);

    // SAFETY: task is Dead — no outstanding references
    // (waiters were flushed in `exit_current`, the pool
    // is the last owner of the handle). Reclaim the
    // Box<ZoTask> + its 256 KB stack.
    unsafe {
      drop(Box::from_raw(tp.0));
    }
  }
}

/// Try stealing half of a neighbor's shared queue.
/// Returns `true` if any work was stolen.
fn try_steal(my_id: usize, n: usize, queues: &[SharedQueue]) -> bool {
  for offset in 1..n {
    let victim = (my_id + offset) % n;

    let mut vq = queues[victim].lock().expect("pool queue poisoned");
    let half = vq.len().div_ceil(2);

    if half == 0 {
      continue;
    }

    let stolen: Vec<TaskPtr> = vq.drain(..half).collect();

    drop(vq);

    let mut mine = queues[my_id].lock().expect("pool queue poisoned");

    for tp in stolen {
      mine.push_back(tp);
    }

    return true;
  }

  false
}

// ===== Tests =====

// ===== FFI exports for core/thread.zo =====

/// Create a pool with `n` worker threads. Returns an
/// opaque handle (leaked `Box<Pool>` pointer).
///
/// # Safety
///
/// No preconditions.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_new(n: i32) -> i64 {
  let workers = if n > 0 { n as usize } else { 1 };
  let pool = Box::new(Pool::new(workers));

  Box::into_raw(pool) as i64
}

/// Submit a zero-arg function to the pool.
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_spawn(
  handle: i64,
  callee: extern "C-unwind" fn(),
) {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.spawn(callee);
}

/// Submit a 1-arg function to the pool. `arg0` rides as a
/// raw word and is replayed into the callee by the task
/// shim (e.g. a shared buffer handle or a band index).
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_spawn_1(
  handle: i64,
  callee: extern "C-unwind" fn(u64),
  arg0: u64,
) {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.spawn_1(callee, arg0);
}

/// Submit a 2-arg function to the pool.
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_spawn_2(
  handle: i64,
  callee: extern "C-unwind" fn(u64, u64),
  arg0: u64,
  arg1: u64,
) {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.spawn_2(callee, arg0, arg1);
}

/// Submit a 3-arg function to the pool — the green-task
/// argument ceiling.
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_spawn_3(
  handle: i64,
  callee: extern "C-unwind" fn(u64, u64, u64),
  arg0: u64,
  arg1: u64,
  arg2: u64,
) {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.spawn_3(callee, arg0, arg1, arg2);
}

/// Block until all submitted tasks complete.
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_wait_idle(handle: i64) {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.wait_idle();
}

/// Shutdown the pool — drain queues and join workers.
/// Consumes the handle.
///
/// # Safety
///
/// `handle` must be a live pool (or 0 for no-op).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_shutdown(handle: i64) {
  if handle != 0 {
    let pool = unsafe { Box::from_raw(handle as *mut Pool) };

    pool.shutdown();
  }
}

/// Number of worker threads in the pool.
///
/// # Safety
///
/// `handle` must be a live pool from `zo_pool_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_pool_worker_count(handle: i64) -> i32 {
  let pool = unsafe { &*(handle as *const Pool) };

  pool.queues.len() as i32
}

#[cfg(test)]
mod tests {
  use super::*;

  use std::sync::atomic::AtomicU32;

  // Each test owns its own `static` counter + its
  // own `extern "C-unwind" fn` — the calling
  // convention forbids captures, so the only way to
  // observe a task's side effect is through a fixed-
  // address location. One counter per test keeps the
  // tests independent so they can run concurrently
  // under `cargo test` without racing on shared
  // state.

  #[test]
  fn pool_runs_submitted_tasks_across_workers() {
    static COUNTER: AtomicU32 = AtomicU32::new(0);

    extern "C-unwind" fn inc() {
      COUNTER.fetch_add(1, Ordering::SeqCst);
    }

    COUNTER.store(0, Ordering::SeqCst);

    let pool = Pool::new(4);

    for _ in 0..1_000 {
      pool.spawn(inc);
    }

    pool.wait_idle();

    assert_eq!(COUNTER.load(Ordering::SeqCst), 1_000);
    assert_eq!(pool.pending(), 0);

    pool.shutdown();
  }

  #[test]
  fn pool_with_single_worker_still_runs() {
    // Edge case: a pool with exactly one worker
    // degrades to a single-threaded scheduler. No
    // stealing possible. Validates the steal-skip path.
    static COUNTER: AtomicU32 = AtomicU32::new(0);

    extern "C-unwind" fn inc() {
      COUNTER.fetch_add(1, Ordering::SeqCst);
    }

    COUNTER.store(0, Ordering::SeqCst);

    let pool = Pool::new(1);

    for _ in 0..100 {
      pool.spawn(inc);
    }

    pool.wait_idle();

    assert_eq!(COUNTER.load(Ordering::SeqCst), 100);

    pool.shutdown();
  }

  /// A pool task that waits for bytes on a descriptor is woken
  /// when they arrive. The kernel reports them to the worker's
  /// own selector, so the worker has to ask it.
  #[test]
  fn pool_task_parked_on_a_descriptor_wakes() {
    use std::sync::atomic::AtomicI32;

    static READ_FD: AtomicI32 = AtomicI32::new(-1);
    static RECEIVED: AtomicI32 = AtomicI32::new(-1);

    extern "C-unwind" fn read_one_byte() {
      let mut byte = 0u8;
      let fd = i64::from(READ_FD.load(Ordering::SeqCst));
      let count = unsafe { crate::net::zo_net_read(fd, &mut byte, 1) };

      if count == 1 {
        RECEIVED.store(i32::from(byte), Ordering::SeqCst);
      }
    }

    let mut fds = [0i32; 2];

    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);

    unsafe {
      let flags = libc::fcntl(fds[0], libc::F_GETFL);

      libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    READ_FD.store(fds[0], Ordering::SeqCst);

    let pool = Pool::new(1);

    pool.spawn(read_one_byte);

    // Long enough for the task to find the pipe empty and park.
    thread::sleep(Duration::from_millis(50));

    assert_eq!(unsafe { libc::write(fds[1], b"z".as_ptr().cast(), 1) }, 1);

    for _ in 0..200 {
      if RECEIVED.load(Ordering::SeqCst) >= 0 {
        break;
      }

      thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(RECEIVED.load(Ordering::SeqCst), i32::from(b'z'));

    pool.shutdown();

    unsafe {
      libc::close(fds[0]);
      libc::close(fds[1]);
    }
  }

  /// A task that has yielded waits in its worker's own queue.
  /// Shutdown frees it with the tasks never started, so nothing
  /// is counted as pending once the workers are gone.
  #[test]
  fn shutdown_frees_a_task_that_yielded() {
    static STARTED: AtomicU32 = AtomicU32::new(0);

    extern "C-unwind" fn yield_for_ever() {
      STARTED.store(1, Ordering::SeqCst);

      loop {
        unsafe { scheduler::yield_now() };
      }
    }

    let pool = Pool::new(1);
    let pending = Arc::clone(&pool.pending);

    pool.spawn(yield_for_ever);

    for _ in 0..200 {
      if STARTED.load(Ordering::SeqCst) == 1 {
        break;
      }

      thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(STARTED.load(Ordering::SeqCst), 1);

    pool.shutdown();

    assert_eq!(pending.load(Ordering::SeqCst), 0);
  }

  #[test]
  fn pool_work_stealing_balances_load() {
    // Submit all work before workers get a chance to
    // pick up — stealing should rebalance. With 10k
    // tasks and 8 workers, the initial "emptiest
    // queue" heuristic still produces skew; stealing
    // must smooth it out.
    static COUNTER: AtomicU32 = AtomicU32::new(0);

    extern "C-unwind" fn inc() {
      COUNTER.fetch_add(1, Ordering::SeqCst);
    }

    COUNTER.store(0, Ordering::SeqCst);

    let pool = Pool::new(8);

    for _ in 0..10_000 {
      pool.spawn(inc);
    }

    pool.wait_idle();

    assert_eq!(COUNTER.load(Ordering::SeqCst), 10_000);

    pool.shutdown();
  }
}
