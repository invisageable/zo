//! Green-task lifecycle.
//!
//! A `ZoTask` owns the state that makes a green task
//! schedulable: a saved `Context`, a dedicated stack, a
//! state machine (`Ready → Running → Blocked|Dead`), a
//! terminal outcome (`Completed | Panicked`), and a
//! waiter list for `await` propagation.
//!
//! `ZoTask` operates hand-in-hand with `scheduler.rs`,
//! which owns the run queue and the yield / drain
//! primitives. This module owns task identity and
//! lifecycle; the scheduler module owns scheduling
//! policy. The boundary:
//!
//! - `task.rs` — `ZoTask`, `task_shim`, `exit_current`,
//!   `zo_task_spawn` / `zo_task_await` ABI exports.
//! - `scheduler.rs` — `yield_now`, `run_one`,
//!   `drain_until_dead`, thread-local queue state.
//!
//! `zo_task_spawn` / `zo_task_await` are the stable
//! ABI symbols the ARM codegen's BL placeholders
//! resolve against — compiled programs don't know
//! whether they run on green tasks or OS threads.

use crate::ctxsw::{Context, ctx_switch};
use crate::scheduler;
use crate::stack::TaskStack;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// Lifecycle states a task moves through. The state
/// machine is driven entirely by the scheduler thread
/// (single OS thread per scheduler).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskState {
  /// On the run queue, waiting for a turn.
  Ready,
  /// Currently executing on the scheduler's OS thread.
  Running,
  /// Parked on a channel wait queue, task handle, or
  /// similar — not on the run queue. Wake-up
  /// transitions back to `Ready`.
  Blocked,
  /// Task body has returned (normally or via panic).
  /// The task struct lives until its waiters and/or
  /// the explicit `zo_task_await` consume it.
  Dead,
}

/// Terminal outcome of a task body.
///
/// We store the outcome rather than unwinding across
/// the FFI boundary — the caller of `zo_task_await`
/// re-raises if `Panicked`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskOutcome {
  /// Body hasn't returned yet.
  Running,
  /// Normal return. The current shape doesn't thread
  /// the return value back; a richer
  /// `Completed(Vec<u8>)` would wire the type-aware
  /// return path.
  Completed,
  /// Body panicked. Payload is currently discarded;
  /// carrying it would require a Box<dyn Any> in the
  /// task struct.
  Panicked,
}

/// A `*mut ZoTask` that may sit in a queue another OS thread
/// reads: a channel wait list, a pool's submission queue, a wake
/// inbox.
///
/// # Safety
///
/// Sending the pointer is sound because a queue transfers the
/// task: whoever pops it is the only one that touches the task
/// until it queues it again.
#[derive(Copy, Clone)]
pub(crate) struct TaskPtr(pub(crate) *mut ZoTask);

unsafe impl Send for TaskPtr {}

/// A task — either a green task multiplexed on the
/// scheduler or a dedicated OS thread. Two-tier spawn
/// surfaces both kinds through the same `*mut ZoTask`
/// handle; `threaded` is the discriminator.
///
/// Most fields are green-task-only. For a threaded
/// task, `ctx` / `state` / `_stack` / `waiters` carry
/// default / empty values — the OS thread runs the
/// user callee directly without any scheduler
/// involvement, so the scheduler fields are
/// unused. Keeping them on the struct (with a ~zero
/// cost for an empty `Box<[u8]>`) avoids branching
/// every scheduler access on the task kind.
pub struct ZoTask {
  /// Saved CPU state — restored on every resume, saved
  /// on every yield. Green-only.
  pub ctx: Context,
  /// Where the task is in its lifecycle. Green-only.
  pub state: TaskState,
  /// How the task ended, once `state == Dead`.
  /// Green-only; threaded tasks carry their outcome
  /// inside `threaded.outcome` because it transitions
  /// from a different OS thread.
  pub outcome: TaskOutcome,
  /// Task-owned stack. Virtual reservation with a
  /// growable committed prefix. Lives inline inside
  /// the `Box<ZoTask>` heap allocation — its address
  /// is stable for the task's lifetime, which is what
  /// the fault-handler registry requires. `None` for
  /// threaded tasks, which run on the pthread's own
  /// kernel-managed stack.
  _stack: Option<TaskStack>,
  /// User callee address, passed via `x20` to the task
  /// shim on first enter. Stored to survive the Box's
  /// move during construction. Green-only.
  user_entry_addr: u64,
  /// Tasks that have parked on `await`-ing this one.
  /// Green-only.
  pub waiters: Vec<*mut ZoTask>,
  /// Set by a pool when it takes the task in. The pool frees such
  /// a task when it dies and counts it as pending until then. A
  /// task a pool worker merely runs, like one spawned from inside
  /// a pool task, is not the pool's to free. Green-only.
  pub pool_owned: bool,
  /// Set by `zo_task_detach` when the program discards the
  /// handle: nobody will await this task, so the scheduler frees
  /// it as soon as it is dead. Green-only.
  pub detached: bool,
  /// Set when the descriptor this task is parked on gets closed.
  /// The park then reports a closed descriptor: a retry would
  /// reach whatever the kernel has given that number since.
  /// Green-only.
  pub descriptor_closed: bool,
  /// Cancellation flag. Set by `zo_task_cancel`;
  /// queried by `zo_task_is_cancelled` and (future)
  /// yield-site cancellation polls. Inline — the
  /// supervisor already holds a `*mut ZoTask` handle
  /// and writes through it directly; no Arc overhead.
  pub cancelled: AtomicBool,
  /// The callee's register arguments, by parameter position.
  /// `zo_task_spawn_N` fills the first `N`; `zo_task_spawn_args`
  /// fills all eight. The matching shim replays them before
  /// jumping to the user callee. Green-only.
  user_args: SpawnArgs,
  /// Return value captured by the task shim when the
  /// user callee completes normally. Read back by
  /// `zo_task_await` and returned through X0. For
  /// void-returning user fns, the shim transmutes to
  /// `fn(..) -> u64` anyway — the extra u64 in X0 at
  /// return is simply ignored by the caller. Green-
  /// only (threaded tasks don't surface a value yet).
  ret_value: u64,
  /// Threaded-kind extension — `Some` when this task
  /// owns a pthread running the user callee; `None`
  /// for the common green-task case.
  threaded: Option<Box<ThreadedData>>,
}

/// Number of arguments the C ABI passes in general-purpose
/// registers, and again in floating-point registers.
pub const SPAWN_REGISTER_ARGS: usize = 8;

/// The register arguments of a spawned callee, indexed by
/// parameter position. zo passes parameter `i` in `X_i` when it
/// is integer-class and in `D_i` when it is a float, so one slot
/// per position covers both: the shim loads slot `i` into `X_i`
/// and, reinterpreted as a double, into `D_i`, and the callee
/// reads the one its type selects.
///
/// Generated code fills one on its stack and passes its address
/// to [`zo_task_spawn_args`] or [`zo_task_spawn_thread_args`],
/// which copy it before they return. A slot past the callee's
/// last parameter may hold anything.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
pub struct SpawnArgs(pub [u64; SPAWN_REGISTER_ARGS]);

impl SpawnArgs {
  /// Call the function at `entry_addr` with every argument
  /// register loaded from `self`, and return what it leaves in
  /// the integer return register.
  ///
  /// # Safety
  ///
  /// `entry_addr` must be the address of a live zo function that
  /// takes at most eight parameters.
  unsafe fn call(&self, entry_addr: u64) -> u64 {
    type Entry = extern "C-unwind" fn(
      u64,
      u64,
      u64,
      u64,
      u64,
      u64,
      u64,
      u64,
      f64,
      f64,
      f64,
      f64,
      f64,
      f64,
      f64,
      f64,
    ) -> u64;

    // SAFETY: caller contract. Passing more register arguments
    // than the callee declares is sound under the C ABI: the
    // callee never reads them, and they are caller-saved.
    let entry = unsafe {
      std::mem::transmute::<*const (), Entry>(entry_addr as *const ())
    };
    let [g0, g1, g2, g3, g4, g5, g6, g7] = self.0;
    let [f0, f1, f2, f3, f4, f5, f6, f7] = self.0.map(f64::from_bits);

    entry(
      g0, g1, g2, g3, g4, g5, g6, g7, f0, f1, f2, f3, f4, f5, f6, f7,
    )
  }
}

/// Extra state for a threaded task. The `join` handle
/// lives until `zo_task_await` consumes it; `outcome`
/// is written by the spawned pthread before it exits
/// and read back on await.
struct ThreadedData {
  /// pthread handle — `Some` from spawn to await;
  /// `take()`n during await.
  join: Mutex<Option<thread::JoinHandle<()>>>,
  /// Terminal outcome, set by the pthread's own
  /// `catch_unwind` frame before the thread exits.
  outcome: Arc<Mutex<TaskOutcome>>,
}

impl ZoTask {
  /// Allocate a new green task without enqueuing it on
  /// any scheduler. Public so `pool.rs` and
  /// cost-decomposition microbenches in `tests/` can
  /// build tasks without touching the thread-local
  /// run queue.
  pub fn new_green_standalone(user_entry: extern "C-unwind" fn()) -> Box<Self> {
    Self::new_green(user_entry)
  }

  /// Standalone 1-arg green task — same as
  /// [`new_green_standalone`](Self::new_green_standalone)
  /// but the shim replays `arg0` into the callee. Used by
  /// the pool to dispatch a task that carries one argument
  /// (e.g. a shared buffer handle) without touching the
  /// thread-local run queue.
  pub fn new_green_standalone_1(
    user_entry: extern "C-unwind" fn(u64),
    arg0: u64,
  ) -> Box<Self> {
    Self::new_green_1(user_entry, arg0)
  }

  /// Standalone 2-arg green task. See
  /// [`new_green_standalone_1`](Self::new_green_standalone_1).
  pub fn new_green_standalone_2(
    user_entry: extern "C-unwind" fn(u64, u64),
    arg0: u64,
    arg1: u64,
  ) -> Box<Self> {
    Self::new_green_2(user_entry, arg0, arg1)
  }

  /// Standalone 3-arg green task — the green-task argument
  /// ceiling. See
  /// [`new_green_standalone_1`](Self::new_green_standalone_1).
  pub fn new_green_standalone_3(
    user_entry: extern "C-unwind" fn(u64, u64, u64),
    arg0: u64,
    arg1: u64,
    arg2: u64,
  ) -> Box<Self> {
    Self::new_green_3(user_entry, arg0, arg1, arg2)
  }

  /// Allocate a new green task. The task is `Ready`
  /// and its Context bootstraps into [`task_shim`] on
  /// the first `ctx_switch` into it.
  fn new_green(user_entry: extern "C-unwind" fn()) -> Box<Self> {
    let stack = TaskStack::reserve();
    let stack_top = stack.top();

    let mut task = Box::new(Self {
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: Some(stack),
      user_entry_addr: user_entry as *const () as u64,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: SpawnArgs::default(),
      ret_value: 0,
      threaded: None,
    });

    register_task_stack(&task);

    // Carry the task's own address through to the
    // shim, so the shim can read `user_entry_addr` and
    // flip `state` / `outcome` at the end.
    let task_addr = &mut *task as *mut ZoTask as u64;

    task.ctx.bootstrap(stack_top, task_shim, task_addr);

    task
  }

  /// Variant for spawning a 1-arg callee — the
  /// bootstrapped context enters `task_shim_1`, which
  /// pulls `user_arg0` from the task before jumping to
  /// `user_entry(arg0)`.
  fn new_green_1(
    user_entry: extern "C-unwind" fn(u64),
    arg0: u64,
  ) -> Box<Self> {
    let stack = TaskStack::reserve();
    let stack_top = stack.top();

    let mut task = Box::new(Self {
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: Some(stack),
      user_entry_addr: user_entry as *const () as u64,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: SpawnArgs([arg0, 0, 0, 0, 0, 0, 0, 0]),
      ret_value: 0,
      threaded: None,
    });

    register_task_stack(&task);

    let task_addr = &mut *task as *mut ZoTask as u64;

    task.ctx.bootstrap(stack_top, task_shim_1, task_addr);

    task
  }

  /// Variant for spawning a 2-arg callee.
  fn new_green_2(
    user_entry: extern "C-unwind" fn(u64, u64),
    arg0: u64,
    arg1: u64,
  ) -> Box<Self> {
    let stack = TaskStack::reserve();
    let stack_top = stack.top();

    let mut task = Box::new(Self {
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: Some(stack),
      user_entry_addr: user_entry as *const () as u64,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: SpawnArgs([arg0, arg1, 0, 0, 0, 0, 0, 0]),
      ret_value: 0,
      threaded: None,
    });

    register_task_stack(&task);

    let task_addr = &mut *task as *mut ZoTask as u64;

    task.ctx.bootstrap(stack_top, task_shim_2, task_addr);

    task
  }

  /// Variant for a callee that takes its arguments from the full
  /// register set — the bootstrapped context enters
  /// [`task_shim_args`], which replays `args`.
  fn new_green_args(user_entry_addr: u64, args: SpawnArgs) -> Box<Self> {
    let stack = TaskStack::reserve();
    let stack_top = stack.top();

    let mut task = Box::new(Self {
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: Some(stack),
      user_entry_addr,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: args,
      ret_value: 0,
      threaded: None,
    });

    register_task_stack(&task);

    let task_addr = &mut *task as *mut ZoTask as u64;

    task.ctx.bootstrap(stack_top, task_shim_args, task_addr);

    task
  }

  /// Variant for spawning a 3-arg callee.
  fn new_green_3(
    user_entry: extern "C-unwind" fn(u64, u64, u64),
    arg0: u64,
    arg1: u64,
    arg2: u64,
  ) -> Box<Self> {
    let stack = TaskStack::reserve();
    let stack_top = stack.top();

    let mut task = Box::new(Self {
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: Some(stack),
      user_entry_addr: user_entry as *const () as u64,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: SpawnArgs([arg0, arg1, arg2, 0, 0, 0, 0, 0]),
      ret_value: 0,
      threaded: None,
    });

    register_task_stack(&task);

    let task_addr = &mut *task as *mut ZoTask as u64;

    task.ctx.bootstrap(stack_top, task_shim_3, task_addr);

    task
  }

  /// Allocate a new threaded task. The caller is
  /// expected to follow up with [`spawn_thread`], which
  /// creates the pthread and records its `JoinHandle`.
  fn new_threaded_shell() -> Box<Self> {
    Box::new(Self {
      // Scheduler fields unused for threaded tasks;
      // defaults keep them cheap.
      ctx: Context::zeroed(),
      state: TaskState::Ready,
      outcome: TaskOutcome::Running,
      _stack: None,
      user_entry_addr: 0,
      waiters: Vec::new(),
      pool_owned: false,
      detached: false,
      descriptor_closed: false,
      cancelled: AtomicBool::new(false),
      user_args: SpawnArgs::default(),
      ret_value: 0,
      threaded: Some(Box::new(ThreadedData {
        join: Mutex::new(None),
        outcome: Arc::new(Mutex::new(TaskOutcome::Running)),
      })),
    })
  }

  /// True when this task is backed by an OS thread
  /// (`spawn thread fn()`); false for the common
  /// green-task case.
  pub fn is_threaded(&self) -> bool {
    self.threaded.is_some()
  }
}

impl Drop for ZoTask {
  fn drop(&mut self) {
    // Pull the registration before the stack's address
    // can change, then move the stack into the pool.
    // Threaded tasks never register (no `_stack`), so
    // this is a no-op for them.
    if let Some(stack) = self._stack.as_ref() {
      stack.unregister();
    }

    if let Some(stack) = self._stack.take() {
      stack.recycle();
    }
  }
}

/// Publish a freshly-spawned green task's stack to the
/// fault-handler registry. Called once after the
/// `Box<ZoTask>` is built, so the registered pointer
/// points at a heap slot that won't move for the task's
/// lifetime. No-op on a task whose `_stack` is `None`
/// (i.e. the threaded shell, which never sets it).
fn register_task_stack(task: &ZoTask) {
  if let Some(stack) = task._stack.as_ref() {
    stack.register();
  }
}

/// Runs on the task's own stack. Invokes the user
/// callee inside `catch_unwind`, records the outcome,
/// and hands control back to the scheduler via
/// [`exit_current`].
extern "C-unwind" fn task_shim(task_addr: u64) {
  // SAFETY: `task_addr` was set by `ZoTask::new` and
  // the task's `Box<ZoTask>` is still live — the
  // scheduler drops it only after the `Dead`
  // transition is consumed by `await_task`.
  let task = task_addr as *mut ZoTask;
  let user_entry_addr = unsafe { (*task).user_entry_addr };

  // Transmute the user callee as `fn() -> u64`. Zo
  // callees compile with the arm64 C ABI where a
  // return value is left in X0 regardless of the
  // static `unit` / `int` / pointer distinction —
  // reading X0 as `u64` is safe for every return
  // width the ABI emits.
  //
  // SAFETY: `user_entry_addr` was constructed from a
  // valid `extern "C-unwind" fn()` pointer; the arm64
  // ABI allows narrowing the return type between the
  // declared and the transmuted signatures provided
  // the caller only reads the returned X0 bits.
  let user_entry: extern "C-unwind" fn() -> u64 = unsafe {
    std::mem::transmute::<*const (), extern "C-unwind" fn() -> u64>(
      user_entry_addr as *const (),
    )
  };

  // `catch_unwind` needs a `FnOnce()` — wrap so the
  // `u64` return threads through the `Ok` arm.
  let result = catch_unwind(AssertUnwindSafe(|| user_entry()));

  // SAFETY: same task pointer as above, still live.
  unsafe {
    match result {
      Ok(v) => {
        (*task).ret_value = v;
        (*task).outcome = TaskOutcome::Completed;
      }
      Err(_) => {
        (*task).outcome = TaskOutcome::Panicked;
      }
    }
  }

  exit_current();
}

/// 1-arg shim — reads `user_entry_addr` + `user_arg0`
/// from the task, transmutes the address to a 1-arg
/// function pointer, and calls it under `catch_unwind`.
extern "C-unwind" fn task_shim_1(task_addr: u64) {
  let task = task_addr as *mut ZoTask;
  // SAFETY: `task_addr` carries a live `*mut ZoTask` —
  // the box outlives this shim's call frame.
  let (user_entry_addr, [arg0, ..]) =
    unsafe { ((*task).user_entry_addr, (*task).user_args.0) };

  // SAFETY: `user_entry_addr` was built from a valid
  // `extern "C-unwind" fn(u64)` pointer; the arm64 ABI
  // makes reading X0 as `u64` safe for any return
  // width the callee emits (see `task_shim`).
  let user_entry: extern "C-unwind" fn(u64) -> u64 = unsafe {
    std::mem::transmute::<*const (), extern "C-unwind" fn(u64) -> u64>(
      user_entry_addr as *const (),
    )
  };

  let result = catch_unwind(AssertUnwindSafe(|| user_entry(arg0)));

  unsafe {
    match result {
      Ok(v) => {
        (*task).ret_value = v;
        (*task).outcome = TaskOutcome::Completed;
      }
      Err(_) => {
        (*task).outcome = TaskOutcome::Panicked;
      }
    }
  }

  exit_current();
}

/// 2-arg shim — same pattern as `task_shim_1`.
extern "C-unwind" fn task_shim_2(task_addr: u64) {
  let task = task_addr as *mut ZoTask;
  let (user_entry_addr, [arg0, arg1, ..]) =
    unsafe { ((*task).user_entry_addr, (*task).user_args.0) };

  let user_entry: extern "C-unwind" fn(u64, u64) -> u64 = unsafe {
    std::mem::transmute::<*const (), extern "C-unwind" fn(u64, u64) -> u64>(
      user_entry_addr as *const (),
    )
  };

  let result = catch_unwind(AssertUnwindSafe(|| user_entry(arg0, arg1)));

  unsafe {
    match result {
      Ok(v) => {
        (*task).ret_value = v;
        (*task).outcome = TaskOutcome::Completed;
      }
      Err(_) => {
        (*task).outcome = TaskOutcome::Panicked;
      }
    }
  }

  exit_current();
}

/// 3-arg shim — same pattern as `task_shim_1`.
extern "C-unwind" fn task_shim_3(task_addr: u64) {
  let task = task_addr as *mut ZoTask;
  let (user_entry_addr, [arg0, arg1, arg2, ..]) =
    unsafe { ((*task).user_entry_addr, (*task).user_args.0) };

  let user_entry: extern "C-unwind" fn(u64, u64, u64) -> u64 = unsafe {
    std::mem::transmute::<*const (), extern "C-unwind" fn(u64, u64, u64) -> u64>(
      user_entry_addr as *const (),
    )
  };

  let result = catch_unwind(AssertUnwindSafe(|| user_entry(arg0, arg1, arg2)));

  unsafe {
    match result {
      Ok(v) => {
        (*task).ret_value = v;
        (*task).outcome = TaskOutcome::Completed;
      }
      Err(_) => {
        (*task).outcome = TaskOutcome::Panicked;
      }
    }
  }

  exit_current();
}

/// Full-register shim — reads `user_entry_addr` and `user_args`
/// from the task and calls the callee with every argument
/// register loaded, under `catch_unwind`.
extern "C-unwind" fn task_shim_args(task_addr: u64) {
  let task = task_addr as *mut ZoTask;
  // SAFETY: `task_addr` carries a live `*mut ZoTask` — the box
  // outlives this shim's call frame.
  let (user_entry_addr, args) =
    unsafe { ((*task).user_entry_addr, (*task).user_args) };

  // SAFETY: `user_entry_addr` is the callee address generated
  // code passed to `zo_task_spawn_args`, whose contract bounds
  // the callee's parameters.
  let result =
    catch_unwind(AssertUnwindSafe(|| unsafe { args.call(user_entry_addr) }));

  unsafe {
    match result {
      Ok(v) => {
        (*task).ret_value = v;
        (*task).outcome = TaskOutcome::Completed;
      }
      Err(_) => {
        (*task).outcome = TaskOutcome::Panicked;
      }
    }
  }

  exit_current();
}

/// Terminates the current task. Sets `state = Dead`,
/// marks every waiter `Ready`, pushes them to the run
/// queue, then `ctx_switch`es back to the scheduler.
/// Never returns.
/// Terminate the current green task with a specific
/// outcome. Context-switches back to the scheduler
/// without unwinding — zo-generated machine code has
/// no DWARF unwind tables, so this is the only safe
/// exit path for a failed task.
pub fn exit_current_with_outcome(outcome: TaskOutcome) -> ! {
  scheduler::with(|s| {
    let task = s
      .current()
      .expect("exit_current called outside a task context");

    crate::tls::clear_for_task(task);

    unsafe {
      (*task).outcome = outcome;
      (*task).state = TaskState::Dead;

      let waiters = std::mem::take(&mut (*task).waiters);

      for waiter in waiters {
        (*waiter).state = TaskState::Ready;
        s.enqueue(waiter);
      }

      ctx_switch(&raw mut (*task).ctx, s.scheduler_ctx_ptr());
    }
  });

  unsafe { std::hint::unreachable_unchecked() }
}

fn exit_current() -> ! {
  scheduler::with(|s| {
    let task = s
      .current()
      .expect("exit_current called outside a task context");

    crate::tls::clear_for_task(task);

    unsafe {
      (*task).state = TaskState::Dead;

      let waiters = std::mem::take(&mut (*task).waiters);

      for waiter in waiters {
        (*waiter).state = TaskState::Ready;
        s.enqueue(waiter);
      }

      ctx_switch(&raw mut (*task).ctx, s.scheduler_ctx_ptr());
    }
  });

  unsafe { std::hint::unreachable_unchecked() }
}

/// Spawn a new green task. Allocates the ZoTask and
/// pushes it to the scheduler's run queue.
///
/// # Safety
///
/// `user_entry` must be a live function pointer; the
/// returned handle is consumed by [`await_task`] or
/// equivalent.
pub unsafe fn spawn(user_entry: extern "C-unwind" fn()) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_green(user_entry));

  scheduler::with(|s| s.enqueue(task));

  task
}

/// Spawn a 1-arg green task. `arg0` is the single
/// callee argument, passed through to `user_entry` by
/// `task_shim_1` on first scheduler dispatch.
///
/// # Safety
///
/// Same contract as [`spawn`] plus: `user_entry` must
/// be a live `extern "C-unwind" fn(u64)`.
pub unsafe fn spawn_1(
  user_entry: extern "C-unwind" fn(u64),
  arg0: u64,
) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_green_1(user_entry, arg0));

  scheduler::with(|s| s.enqueue(task));

  task
}

/// Spawn a 2-arg green task. See [`spawn_1`].
///
/// # Safety
///
/// `user_entry` must be a live
/// `extern "C-unwind" fn(u64, u64)`.
pub unsafe fn spawn_2(
  user_entry: extern "C-unwind" fn(u64, u64),
  arg0: u64,
  arg1: u64,
) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_green_2(user_entry, arg0, arg1));

  scheduler::with(|s| s.enqueue(task));

  task
}

/// Spawn a 3-arg green task. See [`spawn_1`].
///
/// # Safety
///
/// `user_entry` must be a live
/// `extern "C-unwind" fn(u64, u64, u64)`.
pub unsafe fn spawn_3(
  user_entry: extern "C-unwind" fn(u64, u64, u64),
  arg0: u64,
  arg1: u64,
  arg2: u64,
) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_green_3(user_entry, arg0, arg1, arg2));

  scheduler::with(|s| s.enqueue(task));

  task
}

/// Spawn a new threaded task. Creates a dedicated OS
/// thread (via `std::thread::spawn`, which uses
/// `pthread_create` on POSIX) that runs `user_entry`
/// directly — no scheduler involvement. Panics in the
/// callee are caught and stored in the task's
/// `outcome`, re-raised on the awaiter.
///
/// # Safety
///
/// `user_entry` must be a live function pointer; the
/// returned handle is consumed by [`await_task`] or
/// equivalent.
pub unsafe fn spawn_thread(user_entry: extern "C-unwind" fn()) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_threaded_shell());

  // SAFETY: `task` was just Box::into_raw'd, pointer
  // is valid until the await consumes it; `threaded`
  // is Some by construction of `new_threaded_shell`.
  let threaded = unsafe { (*task).threaded.as_ref().unwrap() };
  let outcome = Arc::clone(&threaded.outcome);

  scheduler::note_remote_thread();

  let join = thread::spawn(move || {
    // `catch_unwind` needs `FnOnce()`; wrap the extern
    // fn in a closure. Zero captures.
    let result = catch_unwind(AssertUnwindSafe(|| user_entry()));

    *outcome.lock().expect("zo-task threaded outcome poisoned") = match result {
      Ok(()) => TaskOutcome::Completed,
      Err(_) => TaskOutcome::Panicked,
    };
  });

  *threaded
    .join
    .lock()
    .expect("zo-task threaded join poisoned") = Some(join);

  task
}

/// Spawn a green task whose callee takes its arguments from the
/// full register set. See [`SpawnArgs`].
///
/// # Safety
///
/// `user_entry_addr` must satisfy the contract of
/// [`SpawnArgs::call`].
pub unsafe fn spawn_args(user_entry_addr: u64, args: SpawnArgs) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_green_args(user_entry_addr, args));

  scheduler::with(|s| s.enqueue(task));

  task
}

/// Spawn a threaded task whose callee takes its arguments from
/// the full register set. The OS thread owns a copy of `args`.
///
/// # Safety
///
/// `user_entry_addr` must satisfy the contract of
/// [`SpawnArgs::call`].
pub unsafe fn spawn_thread_args(
  user_entry_addr: u64,
  args: SpawnArgs,
) -> *mut ZoTask {
  let task = Box::into_raw(ZoTask::new_threaded_shell());

  // SAFETY: `task` was just Box::into_raw'd, pointer is valid
  // until the await consumes it; `threaded` is Some by
  // construction of `new_threaded_shell`.
  let threaded = unsafe { (*task).threaded.as_ref().unwrap() };
  let outcome = Arc::clone(&threaded.outcome);

  scheduler::note_remote_thread();

  let join = thread::spawn(move || {
    // SAFETY: caller contract on `user_entry_addr`.
    let result =
      catch_unwind(AssertUnwindSafe(|| unsafe { args.call(user_entry_addr) }));

    *outcome.lock().expect("zo-task threaded outcome poisoned") = match result {
      Ok(_) => TaskOutcome::Completed,
      Err(_) => TaskOutcome::Panicked,
    };
  });

  *threaded
    .join
    .lock()
    .expect("zo-task threaded join poisoned") = Some(join);

  task
}

/// Await `target`. Handles both kinds:
///
/// - **Threaded**: pthread-join the OS thread. Read
///   the stored outcome; re-raise if `Panicked`.
/// - **Green**: if called from another task, park the
///   caller until the target dies; if called from the
///   non-task scheduler thread (main inside a nursery),
///   drain the run queue.
///
/// # Safety
///
/// `target` must be a `*mut ZoTask` produced by
/// [`spawn`] or [`spawn_thread`] (or their C ABI
/// equivalents) and not yet freed.
pub unsafe fn await_task(target: *mut ZoTask) -> u64 {
  // Threaded path — pthread_join; no scheduler.
  // SAFETY: caller contract.
  if unsafe { (*target).is_threaded() } {
    // SAFETY: same.
    let threaded = unsafe { (*target).threaded.as_ref().unwrap() };

    let join = threaded
      .join
      .lock()
      .expect("zo-task threaded join poisoned")
      .take();

    if let Some(handle) = join {
      // The `catch_unwind` inside the thread already
      // stored the outcome; the Err here only fires
      // if the thread itself (not the user callee)
      // somehow panicked — propagate that directly.
      if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
      }
    }

    let outcome_snapshot = *threaded
      .outcome
      .lock()
      .expect("zo-task threaded outcome poisoned");

    // SAFETY: exclusive ownership transfers now.
    drop(unsafe { Box::from_raw(target) });

    if matches!(outcome_snapshot, TaskOutcome::Panicked) {
      panic!("zo-task panicked — propagating to awaiter");
    }

    // Threaded tasks don't capture a return value
    // yet — the OS thread doesn't go through the
    // shim's `catch_unwind(|| user_entry())` path.
    return 0;
  }

  // Green path (existing).
  let caller = scheduler::with(|s| s.current());

  match caller {
    Some(current) => {
      // Task-awaiting-task — park + yield.
      // SAFETY: caller contract.
      if unsafe { (*target).state } != TaskState::Dead {
        unsafe {
          (*target).waiters.push(current);
          (*current).state = TaskState::Blocked;
        }

        unsafe { scheduler::yield_now() };

        // Resumed via `exit_current`'s waiter flush.
      }
    }
    None => {
      // Non-task context (main). Drain the scheduler.
      unsafe { scheduler::drain_until_dead(target) };
    }
  }

  // Consume the outcome and free the task struct.
  // SAFETY: exclusive ownership transfers to this Box;
  // no one else references `target` after confirming
  // it's Dead.
  let task = unsafe { Box::from_raw(target) };

  if matches!(task.outcome, TaskOutcome::Panicked) {
    panic!("zo-task panicked — propagating to awaiter");
  }

  task.ret_value
}

// ===== C ABI exports =====
//
// ARM codegen emits `BL zo_task_*` placeholders that
// resolve against these symbols at link time.

/// Spawn a new green task. Returns an opaque handle
/// consumed by `zo_task_await`.
///
/// # Safety
///
/// `callee` must be a live `extern "C-unwind"` function
/// pointer. The returned handle remains valid until
/// consumed by `zo_task_await` — dropping it without
/// awaiting leaks the task's stack and ZoTask struct.
/// Drain every ready task in the thread-local
/// scheduler to completion. Called at the close of a
/// `nursery { }` (and `supervise { }`) scope so sibling
/// tasks finish before control exits the scope.
///
/// Re-entrant: safe to call from inside a green task
/// (nested-nursery case). `run_one` snapshots
/// `current` + the global scheduler-ctx slot on the
/// CPU stack and restores them when the inner task
/// yields, so the outer task's later `exit_current`
/// still sees itself as current and the global ctx
/// still points at the outer resume site.
///
/// Idempotent on an empty queue.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_nursery_drain() {
  scheduler::drain_all();
}

/// Spawn a green task.
///
/// # Safety
///
/// `callee` must be a live `extern "C-unwind"`
/// function pointer. The returned task handle is
/// consumed by a later [`zo_task_await`] or
/// implicitly by the nursery drain at scope exit —
/// dropping it without either would leak the task's
/// stack and `ZoTask` struct.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn(
  callee: extern "C-unwind" fn(),
) -> *mut ZoTask {
  unsafe { spawn(callee) }
}

/// Spawn a 1-arg green task.
///
/// # Safety
///
/// `callee` must be a live
/// `extern "C-unwind" fn(u64)`. Same handle-lifetime
/// contract as [`zo_task_spawn`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_1(
  callee: extern "C-unwind" fn(u64),
  arg0: u64,
) -> *mut ZoTask {
  unsafe { spawn_1(callee, arg0) }
}

/// Spawn a 2-arg green task.
///
/// # Safety
///
/// `callee` must be a live
/// `extern "C-unwind" fn(u64, u64)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_2(
  callee: extern "C-unwind" fn(u64, u64),
  arg0: u64,
  arg1: u64,
) -> *mut ZoTask {
  unsafe { spawn_2(callee, arg0, arg1) }
}

/// Spawn a 3-arg green task.
///
/// # Safety
///
/// `callee` must be a live
/// `extern "C-unwind" fn(u64, u64, u64)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_3(
  callee: extern "C-unwind" fn(u64, u64, u64),
  arg0: u64,
  arg1: u64,
  arg2: u64,
) -> *mut ZoTask {
  unsafe { spawn_3(callee, arg0, arg1, arg2) }
}

/// Spawn a new OS-thread-backed task (`spawn thread
/// fn()` in source). Returns an opaque handle
/// consumed by `zo_task_await`.
///
/// # Safety
///
/// `callee` must be a live `extern "C-unwind"`
/// function pointer. The returned handle must be
/// consumed by `zo_task_await`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_thread(
  callee: extern "C-unwind" fn(),
) -> *mut ZoTask {
  unsafe { spawn_thread(callee) }
}

/// Spawn a green task and pass it the arguments in `args`.
/// Generated code uses this entry for every `spawn` that carries
/// arguments.
///
/// # Safety
///
/// `callee` must be a live zo function that takes at most eight
/// parameters. `args` must point to a readable [`SpawnArgs`]; it
/// is copied before this function returns.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_args(
  callee: *const (),
  args: *const SpawnArgs,
) -> *mut ZoTask {
  unsafe { spawn_args(callee as u64, *args) }
}

/// Spawn an OS-thread-backed task (`spawn thread f(a, b)` in
/// source) and pass it the arguments in `args`.
///
/// # Safety
///
/// Same contract as [`zo_task_spawn_args`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_spawn_thread_args(
  callee: *const (),
  args: *const SpawnArgs,
) -> *mut ZoTask {
  unsafe { spawn_thread_args(callee as u64, *args) }
}

/// Give up a task handle that will never be awaited. Generated
/// code calls this for a `spawn` whose result the program
/// discards. A green task is freed by the scheduler when it
/// finishes. A threaded task's handle is freed now: the OS thread
/// keeps what it needs and runs on its own.
///
/// # Safety
///
/// `task` must come from a spawn entry and must not be used
/// again, by `zo_task_await` or anything else.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_detach(task: *mut ZoTask) {
  // SAFETY: caller contract — `task` is live and ours to give up.
  unsafe {
    // A dead green task is past the scheduler's free point, so
    // it is freed here like a threaded one.
    if (*task).is_threaded() || (*task).state == TaskState::Dead {
      drop(Box::from_raw(task));
    } else {
      (*task).detached = true;
    }
  }
}

/// Await a task. Blocks the caller until the task
/// completes. Re-raises a task panic on the caller.
/// Handles both green and threaded tasks.
///
/// # Safety
///
/// `task` must have come from `zo_task_spawn` or
/// `zo_task_spawn_thread` and not yet been awaited.
/// After this call returns, `task` is freed and must
/// not be referenced again.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_await(task: *mut ZoTask) -> u64 {
  if task.is_null() {
    return 0;
  }

  // SAFETY: `await_task` frees the `Box<ZoTask>` after
  // it's done; we read `ret_value` from the boxed task
  // before the drop, and return it through X0.
  unsafe { await_task(task) }
}

/// Mark `task` as cancelled. Sets an atomic flag that
/// the task itself (or a supervisor) can query via
/// [`zo_task_is_cancelled`] and unwind cooperatively.
/// Idempotent — repeated cancels are no-ops.
///
/// # Safety
///
/// `task` must be a live handle from `zo_task_spawn` /
/// `zo_task_spawn_thread` that hasn't yet been awaited.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_cancel(task: *mut ZoTask) {
  if task.is_null() {
    return;
  }

  // SAFETY: caller contract — pointer still live until
  // the matching await consumes it.
  unsafe { (*task).cancelled.store(true, Ordering::SeqCst) };
}

/// Query the cancellation flag for `task`. Returns
/// `true` if a prior [`zo_task_cancel`] has latched
/// the flag.
///
/// # Safety
///
/// Same contract as [`zo_task_cancel`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_task_is_cancelled(
  task: *mut ZoTask,
) -> bool {
  if task.is_null() {
    return false;
  }

  // SAFETY: caller contract.
  unsafe { (*task).cancelled.load(Ordering::SeqCst) }
}

// ===== Tests =====

#[cfg(test)]
mod tests {
  use super::*;

  use std::sync::atomic::{AtomicU32, Ordering};

  /// Increments the `AtomicU32` whose address is
  /// passed in as `counter_addr`. Using a pointer-as-
  /// argument pattern (via `zo_task_spawn_1`) lets
  /// each test own its own counter on the stack —
  /// no shared globals, so tests stay independent
  /// under parallel execution.
  extern "C-unwind" fn increment_at(counter_addr: u64) {
    let counter = counter_addr as *const AtomicU32;

    unsafe { (*counter).fetch_add(1, Ordering::SeqCst) };
  }

  extern "C-unwind" fn yield_then_increment_at(counter_addr: u64) {
    unsafe { scheduler::yield_now() };

    let counter = counter_addr as *const AtomicU32;

    unsafe { (*counter).fetch_add(1, Ordering::SeqCst) };
  }

  extern "C-unwind" fn panicking_task() {
    panic!("intentional green-task panic");
  }

  fn counter_addr(c: &AtomicU32) -> u64 {
    c as *const AtomicU32 as u64
  }

  #[test]
  fn spawn_await_runs_entry_once() {
    scheduler::reset_for_test();

    let counter = AtomicU32::new(0);

    unsafe {
      let task = zo_task_spawn_1(increment_at, counter_addr(&counter));

      zo_task_await(task);
    }

    assert_eq!(counter.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn spawn_many_tasks_all_run() {
    // Fan-out a small batch — proves the run queue
    // drains more than one task per await.
    scheduler::reset_for_test();

    let counter = AtomicU32::new(0);
    let addr = counter_addr(&counter);

    let handles: Vec<*mut ZoTask> = (0..50)
      .map(|_| unsafe { zo_task_spawn_1(increment_at, addr) })
      .collect();

    for h in handles {
      unsafe { zo_task_await(h) };
    }

    assert_eq!(counter.load(Ordering::SeqCst), 50);
  }

  #[test]
  fn tasks_yield_and_resume() {
    // Each task yields once before incrementing; the
    // scheduler must re-queue voluntarily-yielded
    // tasks so they eventually make progress.
    scheduler::reset_for_test();

    let counter = AtomicU32::new(0);
    let addr = counter_addr(&counter);

    let handles: Vec<*mut ZoTask> = (0..10)
      .map(|_| unsafe { zo_task_spawn_1(yield_then_increment_at, addr) })
      .collect();

    for h in handles {
      unsafe { zo_task_await(h) };
    }

    assert_eq!(counter.load(Ordering::SeqCst), 10);
  }

  #[test]
  #[should_panic(expected = "zo-task panicked")]
  fn panicking_task_propagates_to_awaiter() {
    scheduler::reset_for_test();

    unsafe {
      let task = zo_task_spawn(panicking_task);

      zo_task_await(task);
    }
  }

  // ===== stack-growth tests =====
  //
  // Force a green task's stack past the initial
  // committed page so the guard-page handler must
  // fire. Success: the task returns its result and
  // the runtime reports the expected extension count.

  static DEPTH_REACHED: AtomicU32 = AtomicU32::new(0);

  extern "C-unwind" fn recurse_deep(depth_as_u64: u64) {
    fn inner(n: u32) -> u32 {
      // Each frame reserves a fixed local so the
      // compiler cannot tail-call-optimize this into a
      // loop — we need real stack growth, not a single
      // frame that mutates a counter.
      let scratch: [u8; 256] = [0; 256];

      if n == 0 {
        DEPTH_REACHED.store(
          std::hint::black_box(&scratch).len() as u32,
          Ordering::SeqCst,
        );

        return 0;
      }

      std::hint::black_box(&scratch);

      inner(n - 1) + 1
    }

    let d = inner(depth_as_u64 as u32);

    DEPTH_REACHED.store(d, Ordering::SeqCst);
  }

  #[test]
  fn green_task_stack_grows_on_deep_recursion() {
    scheduler::reset_for_test();

    DEPTH_REACHED.store(0, Ordering::SeqCst);

    // 1000 frames × 256 bytes each ≈ 256 KB of stack —
    // well past the initial one-page commit but well
    // inside the 8 MB reservation cap. Reaching depth
    // 1000 is only possible if the fault handler
    // successfully grew the committed prefix multiple
    // times; a broken handler would either crash on
    // the first guard-page write or loop forever.
    unsafe {
      let task = zo_task_spawn_1(recurse_deep, 1000);

      zo_task_await(task);
    }

    assert_eq!(DEPTH_REACHED.load(Ordering::SeqCst), 1000);
  }

  // ===== full-register-argument spawn tests =====

  use std::sync::atomic::AtomicU64;

  static GREEN_ARGS_SEEN: AtomicU64 = AtomicU64::new(0);
  static THREAD_ARGS_SEEN: AtomicU64 = AtomicU64::new(0);

  /// Folds three integers and one float into a value where every
  /// argument sits in its own decimal position, so a dropped or
  /// reordered argument changes the result.
  fn fold_args(ints: [u64; 3], float: f64) -> u64 {
    let [a, b, c] = ints;

    a + b * 10 + c * 100 + (float as u64) * 1_000
  }

  /// A callee with the layout zo gives `(int, int, float, int)`:
  /// X0, X1, D2, X3. The C ABI numbers integer and float
  /// registers on their own, so `_x2` stands in for the unused
  /// X2 and `_d0`, `_d1` for the unused D0 and D1.
  extern "C-unwind" fn record_green_args(
    a: u64,
    b: u64,
    _x2: u64,
    c: u64,
    _d0: f64,
    _d1: f64,
    x: f64,
  ) {
    GREEN_ARGS_SEEN.store(fold_args([a, b, c], x), Ordering::SeqCst);
  }

  /// Same layout as [`record_green_args`], for the threaded test.
  extern "C-unwind" fn record_thread_args(
    a: u64,
    b: u64,
    _x2: u64,
    c: u64,
    _d0: f64,
    _d1: f64,
    x: f64,
  ) {
    THREAD_ARGS_SEEN.store(fold_args([a, b, c], x), Ordering::SeqCst);
  }

  /// Arguments for `(int, int, float, int)`, by position.
  fn two_ints_a_float_an_int() -> SpawnArgs {
    SpawnArgs([1, 2, 4.0_f64.to_bits(), 3, 0, 0, 0, 0])
  }

  #[test]
  fn green_spawn_passes_every_register_argument() {
    let args = two_ints_a_float_an_int();

    unsafe {
      let task = zo_task_spawn_args(record_green_args as *const (), &args);

      zo_task_await(task);
    }

    assert_eq!(GREEN_ARGS_SEEN.load(Ordering::SeqCst), 4_321);
  }

  #[test]
  fn threaded_spawn_passes_every_register_argument() {
    let args = two_ints_a_float_an_int();

    unsafe {
      let task =
        zo_task_spawn_thread_args(record_thread_args as *const (), &args);

      assert!((*task).is_threaded());

      zo_task_await(task);
    }

    assert_eq!(THREAD_ARGS_SEEN.load(Ordering::SeqCst), 4_321);
  }

  // ===== detached tasks =====

  static DETACHED_RUNS: AtomicU32 = AtomicU32::new(0);

  extern "C-unwind" fn count_detached_run() {
    DETACHED_RUNS.fetch_add(1, Ordering::SeqCst);
  }

  /// A detached task still runs, and the scheduler frees it once
  /// it is dead.
  #[test]
  fn detached_tasks_run_and_are_freed() {
    const TASKS: u32 = 1_000;

    let freed_before = scheduler::DETACHED_FREED.load(Ordering::SeqCst);

    DETACHED_RUNS.store(0, Ordering::SeqCst);

    for _ in 0..TASKS {
      unsafe {
        zo_task_detach(zo_task_spawn(count_detached_run));
        zo_nursery_drain();
      }
    }

    let freed = scheduler::DETACHED_FREED.load(Ordering::SeqCst) - freed_before;

    assert_eq!(DETACHED_RUNS.load(Ordering::SeqCst), TASKS);
    assert!(freed >= TASKS as u64, "freed {freed} of {TASKS}");
  }

  #[test]
  fn detaching_a_threaded_task_frees_its_handle() {
    unsafe {
      let task = zo_task_spawn_thread(noop_thread_entry);

      zo_task_detach(task);
    }
  }

  // ===== stack overflow =====

  /// Recurses until `depth` runs out, with a frame large enough
  /// that the cap is far past the 8 MiB reservation. The cap keeps
  /// a broken guard page from eating memory without bound: the
  /// child would then return and the test would fail on its exit
  /// status.
  extern "C-unwind" fn recurse_past_the_stack(depth: u64) -> u64 {
    let frame = [depth as u8; 512];

    if depth == 0 {
      return 0;
    }

    let below = recurse_past_the_stack(depth - 1);

    below + std::hint::black_box(&frame)[0] as u64
  }

  /// A task that outgrows its stack must end the process with a
  /// fault and a message. Without a guard page it would write into
  /// the stack of the task in the next slot and carry on.
  ///
  /// Driven through a child process: the fault kills the process
  /// that runs it.
  #[cfg(unix)]
  #[test]
  fn task_stack_overflow_ends_the_process_with_a_message() {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const GUARD: &str = "ZO_TASK_STACK_OVERFLOW_CHILD";
    const TEST: &str =
      "task::tests::task_stack_overflow_ends_the_process_with_a_message";
    /// 65,536 frames of at least 512 bytes: four times the stack.
    const DEPTH: u64 = 65_536;

    if std::env::var_os(GUARD).is_some() {
      unsafe {
        // A neighbour in the slot below, alive across the
        // overflow.
        let neighbour = zo_task_spawn(noop_thread_entry);
        let task = zo_task_spawn_1(
          std::mem::transmute::<
            extern "C-unwind" fn(u64) -> u64,
            extern "C-unwind" fn(u64),
          >(recurse_past_the_stack),
          DEPTH,
        );

        zo_task_await(task);
        zo_task_await(neighbour);
      }

      return;
    }

    let exe = std::env::current_exe().expect("test binary path");
    let mut child = Command::new(exe)
      .args(["--exact", TEST])
      .env(GUARD, "1")
      .stdout(Stdio::null())
      .stderr(Stdio::piped())
      .spawn()
      .expect("spawn child");

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
      if let Some(status) = child.try_wait().expect("try_wait") {
        break status;
      }

      if Instant::now() > deadline {
        let _ = child.kill();

        panic!("child did not stop after overflowing its stack");
      }

      std::thread::sleep(Duration::from_millis(20));
    };

    let mut stderr = String::new();

    child
      .stderr
      .take()
      .expect("child stderr")
      .read_to_string(&mut stderr)
      .expect("read child stderr");

    let signal = status.signal();

    assert!(
      signal == Some(libc::SIGSEGV) || signal == Some(libc::SIGBUS),
      "expected a fault, got {status:?}; stderr: {stderr}"
    );
    assert!(
      stderr.contains("zo: stack overflow in a task"),
      "stderr: {stderr}"
    );
  }

  // ===== threaded-spawn tests =====

  extern "C-unwind" fn noop_thread_entry() {}

  #[test]
  fn threaded_spawn_runs_on_dedicated_os_thread() {
    // A threaded task runs on its own OS thread — no
    // scheduler involvement. This proves the `spawn
    // thread fn()` surface path works end-to-end:
    // pthread_create → callee → pthread_join. Success
    // is `await` returning after the pthread exits;
    // the join acts as the synchronization proof.
    unsafe {
      let task = zo_task_spawn_thread(noop_thread_entry);

      assert!((*task).is_threaded());

      zo_task_await(task);
    }
  }

  #[test]
  #[should_panic(expected = "zo-task panicked")]
  fn panicking_threaded_task_propagates_to_awaiter() {
    unsafe {
      let task = zo_task_spawn_thread(panicking_task);

      zo_task_await(task);
    }
  }

  // ===== cancellation tests =====

  #[test]
  fn cancel_sets_latched_flag() {
    scheduler::reset_for_test();

    let counter = AtomicU32::new(0);

    unsafe {
      let task = zo_task_spawn_1(increment_at, counter_addr(&counter));

      assert!(!zo_task_is_cancelled(task));

      zo_task_cancel(task);

      assert!(zo_task_is_cancelled(task));

      // Idempotent — re-cancel stays true.
      zo_task_cancel(task);
      assert!(zo_task_is_cancelled(task));

      zo_task_await(task);
    }
  }

  #[test]
  fn cancel_null_is_safe_noop() {
    unsafe {
      zo_task_cancel(std::ptr::null_mut());
      assert!(!zo_task_is_cancelled(std::ptr::null_mut()));
    }
  }

  #[test]
  fn green_and_threaded_tasks_coexist() {
    // Spawn both kinds; each awaits independently.
    // The green side runs through the scheduler; the
    // threaded side takes the pthread path. Success
    // is: both `await` calls return, and the green
    // task observably incremented its counter.
    scheduler::reset_for_test();

    let counter = AtomicU32::new(0);

    unsafe {
      let green = zo_task_spawn_1(increment_at, counter_addr(&counter));
      let threaded = zo_task_spawn_thread(noop_thread_entry);

      zo_task_await(green);
      zo_task_await(threaded);
    }

    assert_eq!(counter.load(Ordering::SeqCst), 1);
  }
}
