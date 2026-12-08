//! Mark-and-sweep garbage collector.
//!
//! This module is the production GC for the Lua runtime — a single-threaded
//! precise tracing collector with incremental and generational paths plus
//! forward/backward write barriers. `GcRef<T>` (in `lua-types`) is a type
//! alias for this crate's `Gc<T>`; an earlier revision backed `GcRef<T>`
//! with a plain `Rc<T>` instead.
//!
//! # Vocabulary
//!
//! - **Gc<T>**: a pointer-sized handle. `Copy + Clone`. Replaces `GcRef<T>`.
//! - **GcBox<T>**: the heap allocation; contains a header and the value.
//! - **GcHeader**: per-object metadata (color, age, finalized flag, and an
//!   intrusive `next` pointer for exactly one heap owner list). The grayagain
//!   revisit set is heap-owned (`Heap::grayagain`), not an intrusive link.
//! - **Trace**: trait every GC-rooted type implements. The `trace` method
//!   walks all `Gc<_>` fields and calls `Marker::mark` on each.
//! - **Marker**: passed to `trace`; carries the gray queue.
//! - **Heap**: owns the allgc/finobj/tobefnz list heads, byte counters, and
//!   GC state machine.
//!
//! # Safety model
//!
//! All `unsafe` is confined to this crate (per `harness/unsafe-budgets.toml`).
//! The invariants are:
//!
//! 1. Every `Gc<T>` points to a valid, allocated, not-yet-swept `GcBox<T>`.
//! 2. The intrusive heap lists are consistent: traversing `header.next` from
//!    `Heap.head`, `Heap.finobj`, and `Heap.tobefnz` reaches every live
//!    heap-owned `GcBox` exactly once.
//! 3. After `Heap::full_collect(roots)`, every `Gc<T>` reachable from `roots`
//!    is still valid; unreachable boxes are dropped and deallocated.
//!
//! # Allocation paths
//!
//! `GcRef::new(value)` (in `lua-types`) allocates through
//! `state.heap().allocate(value)`, joining the active heap's owner lists; a
//! guard-less call panics rather than silently falling back to an
//! untracked allocation (issue #249). `Gc::new_uncollected` remains a
//! separate, explicit escape hatch for the rare detached/process-lifetime
//! case — it allocates a `GcBox` but does not register it in any heap.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::marker::PhantomData;
use std::ptr::NonNull;

#[derive(Default)]
struct IdentityHasher {
    value: u64,
}

impl Hasher for IdentityHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        for &byte in bytes {
            self.value ^= u64::from(byte);
            self.value = self.value.wrapping_mul(PRIME);
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.value = i as u64;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.value = i;
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut x = self.value;
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
}

type IdentityBuildHasher = BuildHasherDefault<IdentityHasher>;
type IdentityHashSet = HashSet<usize, IdentityBuildHasher>;
type IdentityHashMap<V> = HashMap<usize, V, IdentityBuildHasher>;

// ──────────────────────────────────────────────────────────────────────────
// Scoped thread-local HeapGuard
//
// Lua's C API supports multiple `lua_State`s on one OS thread (sandbox-per-
// state is a real embedding pattern). We honor that by stacking the
// currently-active heap rather than holding a single slot. `HeapGuard::push`
// activates a heap; drop pops it.
//
// `with_current_heap(...)` exposes the top of the stack only for the dynamic
// extent of a closure — used by `GcRef::new` call sites that don't have
// `&mut LuaState` in scope.
// ──────────────────────────────────────────────────────────────────────────

thread_local! {
    static CURRENT_HEAP_STACK: RefCell<Vec<std::rc::Rc<Heap>>> = const { RefCell::new(Vec::new()) };
}

/// A scoped guard for the currently-active heap. Pushed at entry to
/// `state.run()` / `state.protected_call()` / `state.load()`; popped on
/// drop. Supports nesting (multiple LuaStates on one thread).
///
/// Holds a strong `Rc<Heap>` on the TLS stack (issue #252): the guard is
/// sound with no outlives contract — a guard that outlives its `Lua` keeps
/// the heap alive until the guard pops, rather than dangling. Guards are
/// function-scoped everywhere in-tree, so the lifetime extension is
/// transient by construction.
///
/// `!Send`/`!Sync` (via the `Rc` it carries): the stack it pops lives in
/// this thread's TLS, so moving a guard to another thread would pop the
/// wrong stack. The guard keeps its own copy of the heap handle so `Drop`
/// can assert it pops the frame it pushed.
pub struct HeapGuard {
    heap: std::rc::Rc<Heap>,
}

impl HeapGuard {
    /// Push `heap` onto the active stack. Returns a guard; dropping it pops.
    pub fn push(heap: &std::rc::Rc<Heap>) -> Self {
        CURRENT_HEAP_STACK.with(|stack| stack.borrow_mut().push(std::rc::Rc::clone(heap)));
        HeapGuard {
            heap: std::rc::Rc::clone(heap),
        }
    }
}

impl Drop for HeapGuard {
    fn drop(&mut self) {
        CURRENT_HEAP_STACK.with(|stack| {
            let popped = stack.borrow_mut().pop();
            debug_assert!(
                popped
                    .as_ref()
                    .is_some_and(|top| std::rc::Rc::ptr_eq(top, &self.heap)),
                "HeapGuard::drop popped a frame it did not push — guards must \
                 drop in reverse push order on the thread that created them"
            );
        });
    }
}

/// RAII handle for a heap bootstrap window; created by
/// [`Heap::bootstrap_scope`], ends the window on drop. Exists so error paths
/// (`?` during stdlib install, `lua_open` failure) cannot leave the heap
/// stuck in bootstrap mode the way a manual `end_bootstrap` call can.
///
/// Sound with no lifetime and no unsafe: the scope shares ownership of the
/// heap's depth counter (`Rc<Cell<usize>>`), so a scope that outlives its
/// heap decrements a still-live cell instead of dereferencing a dead heap —
/// the count on a dead heap is meaningless but harmless. (Contrast with
/// [`HeapGuard::push`]'s raw-pointer contract, tracked for the same
/// treatment in the heap-ownership follow-up.)
pub struct BootstrapScope {
    depth: std::rc::Rc<Cell<usize>>,
}

impl Drop for BootstrapScope {
    fn drop(&mut self) {
        let depth = self.depth.get();
        debug_assert!(depth > 0, "BootstrapScope dropped with zero depth");
        self.depth.set(depth.saturating_sub(1));
    }
}

thread_local! {
    static DETACHED_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

/// Total detached ([`Gc::new_uncollected`]) allocations made on this thread
/// since it started. Leak canaries assert a zero delta across embedding
/// scenarios. This counter deliberately lives outside the heap's own
/// bookkeeping: detached boxes never touch `bytes`/`objects`, which is
/// exactly the blind spot that hid issue #249 — a mechanism must not be
/// verified with bookkeeping it maintains itself.
pub fn detached_allocations() -> usize {
    DETACHED_ALLOCATIONS.with(|c| c.get())
}

/// Runs `f` with a reference to the currently-active heap, or `None` if no
/// `HeapGuard` is in scope.
///
/// The heap reference is deliberately scoped to the closure. This avoids the
/// previous `current_heap() -> Option<&'static Heap>` lifetime lie while still
/// supporting legacy `GcRef::new` call sites that do not receive `&mut LuaState`.
pub fn with_current_heap<R>(f: impl for<'a> FnOnce(Option<&'a std::rc::Rc<Heap>>) -> R) -> R {
    let top = CURRENT_HEAP_STACK.with(|stack| stack.borrow().last().cloned());
    f(top.as_ref())
}

/// A non-owning heap identity handle for weak references (issue #252):
/// holds a `Weak<Heap>`, so a `GcWeak` that outlives its heap answers
/// "does the heap still contain my target" with a plain `false` — after
/// sweep *or* after heap teardown, indistinguishably — instead of
/// dereferencing freed memory. No unsafe, no outlives contract.
#[derive(Clone, Debug)]
pub struct HeapRef {
    weak: std::rc::Weak<Heap>,
}

impl HeapRef {
    pub fn from_heap(heap: &std::rc::Rc<Heap>) -> Self {
        HeapRef {
            weak: std::rc::Rc::downgrade(heap),
        }
    }

    pub fn contains_allocation(&self, identity: usize, token: usize) -> bool {
        match self.weak.upgrade() {
            Some(heap) => heap.contains_allocation(identity, token),
            None => false,
        }
    }
}

/// A traced color in the tri-color invariant.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Color {
    /// Not yet visited in the current cycle. The collector alternates between
    /// two white bits so allocations made during sweep are not collected by
    /// the cycle already in progress.
    White0,
    /// Alternate white bit.
    White1,
    /// Visited; outgoing references not yet traced.
    Gray,
    /// Fully traced; no outgoing pointers to white objects.
    Black,
}

impl Color {
    pub fn is_white(self) -> bool {
        matches!(self, Color::White0 | Color::White1)
    }

    fn other_white(self) -> Self {
        match self {
            Color::White0 => Color::White1,
            Color::White1 => Color::White0,
            Color::Gray | Color::Black => self,
        }
    }
}

/// Object age used by Lua's generational collector.
///
/// Mirrors `G_NEW` through `G_TOUCHED2` in `lgc.h`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum GcAge {
    New,
    Survival,
    Old0,
    Old1,
    Old,
    Touched1,
    Touched2,
}

impl GcAge {
    pub fn is_old(self) -> bool {
        !matches!(self, GcAge::New | GcAge::Survival)
    }

    fn next_after_minor(self) -> Self {
        match self {
            GcAge::New => GcAge::Survival,
            GcAge::Survival | GcAge::Old0 => GcAge::Old1,
            GcAge::Old1 | GcAge::Old | GcAge::Touched2 => GcAge::Old,
            GcAge::Touched1 => GcAge::Touched2,
        }
    }
}

/// A Lua 5.1 collect-time finalizability probe for a single userdata.
///
/// Lua 5.1 decides which userdata need finalization at collection time, not
/// at `setmetatable` time: `luaC_separateudata` (`lgc.c`) walks every
/// userdata and, for each white non-finalized one, reads its **live**
/// metatable for `__gc`. This is observably different from 5.2+, where
/// `luaC_checkfinalizer` makes the decision eagerly at `setmetatable` and a
/// `__gc` added to a shared metatable afterwards never takes effect.
///
/// The collector cannot read a userdata's metatable (a VM concept), so the VM
/// supplies one probe per userdata. The collector only stores probes and
/// prunes dead ones via [`is_alive`](Self::is_alive); the VM drives the
/// metatable read and the actual finalizer registration. Probes are erased
/// behind [`std::any::Any`] so the VM can downcast back to its concrete type
/// without the collector naming a VM type.
pub trait Udata51Probe: std::any::Any {
    /// True while the backing userdata box has not yet been swept. Backed by
    /// a weak handle on the VM side, so this is safe to call after a sweep
    /// freed the box.
    fn is_alive(&self) -> bool;

    /// Erased self for VM-side downcast.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Minimal metadata a finalizable VM object must expose for collector-owned
/// finalizer-list bookkeeping.
pub trait FinalizerEntry: Clone {
    fn identity(&self) -> usize;
    fn heap_ptr(&self) -> Option<NonNull<GcBox<dyn Trace>>> {
        None
    }
    fn age(&self) -> GcAge;
    fn is_finalized(&self) -> bool;
    fn set_finalized(&self, finalized: bool);
}

/// Minimal operations needed for collector-owned weak-registry bookkeeping.
pub trait WeakEntry: Clone {
    type Strong: Clone;

    fn identity(&self) -> usize;
    fn list_kind(&self) -> WeakListKind;
    fn upgrade(&self) -> Option<Self::Strong>;
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WeakListKind {
    WeakValues,
    Ephemeron,
    AllWeak,
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct WeakRegistryStats {
    pub tracked: usize,
    pub snapshot_live: usize,
    pub snapshot_dead: usize,
    pub retained: usize,
    pub weak_values: usize,
    pub ephemeron: usize,
    pub all_weak: usize,
}

#[derive(Clone, Debug)]
pub struct WeakRegistry<T: WeakEntry> {
    weak_values: Vec<T>,
    ephemeron: Vec<T>,
    all_weak: Vec<T>,
    last_stats: WeakRegistryStats,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WeakRegistrySnapshot<T> {
    pub weak_values: Vec<T>,
    pub ephemeron: Vec<T>,
    pub all_weak: Vec<T>,
}

impl<T> Default for WeakRegistrySnapshot<T> {
    fn default() -> Self {
        Self {
            weak_values: Vec::new(),
            ephemeron: Vec::new(),
            all_weak: Vec::new(),
        }
    }
}

impl<T> WeakRegistrySnapshot<T> {
    pub fn len(&self) -> usize {
        self.weak_values
            .len()
            .saturating_add(self.ephemeron.len())
            .saturating_add(self.all_weak.len())
    }

    pub fn into_flat(self) -> Vec<T> {
        self.weak_values
            .into_iter()
            .chain(self.ephemeron)
            .chain(self.all_weak)
            .collect()
    }
}

impl<T: WeakEntry> Default for WeakRegistry<T> {
    fn default() -> Self {
        Self {
            weak_values: Vec::new(),
            ephemeron: Vec::new(),
            all_weak: Vec::new(),
            last_stats: WeakRegistryStats::default(),
        }
    }
}

impl<T: WeakEntry> WeakRegistry<T> {
    pub fn len(&self) -> usize {
        self.weak_values
            .len()
            .saturating_add(self.ephemeron.len())
            .saturating_add(self.all_weak.len())
    }

    pub fn stats(&self) -> WeakRegistryStats {
        self.last_stats
    }

    fn list_mut(&mut self, kind: WeakListKind) -> &mut Vec<T> {
        match kind {
            WeakListKind::WeakValues => &mut self.weak_values,
            WeakListKind::Ephemeron => &mut self.ephemeron,
            WeakListKind::AllWeak => &mut self.all_weak,
        }
    }

    pub fn remove_identity(&mut self, id: usize) {
        self.weak_values.retain(|entry| entry.identity() != id);
        self.ephemeron.retain(|entry| entry.identity() != id);
        self.all_weak.retain(|entry| entry.identity() != id);
        self.last_stats.tracked = self.len();
        self.last_stats.retained = self.len();
        self.update_cohort_stats();
    }

    fn update_cohort_stats(&mut self) {
        self.last_stats.weak_values = self.weak_values.len();
        self.last_stats.ephemeron = self.ephemeron.len();
        self.last_stats.all_weak = self.all_weak.len();
    }

    pub fn push_unique(&mut self, entry: T) {
        let id = entry.identity();
        self.remove_identity(id);
        self.list_mut(entry.list_kind()).push(entry);
        self.last_stats.tracked = self.len();
        self.last_stats.retained = self.len();
        self.update_cohort_stats();
    }

    pub fn live_snapshot_by_kind(&mut self) -> WeakRegistrySnapshot<T::Strong> {
        let tracked_before = self.len();
        if tracked_before == 0 {
            self.last_stats = WeakRegistryStats::default();
            return WeakRegistrySnapshot::default();
        }
        let weak_values_capacity = self.weak_values.len();
        let ephemeron_capacity = self.ephemeron.len();
        let all_weak_capacity = self.all_weak.len();
        let mut seen = std::collections::HashSet::<usize>::with_capacity(tracked_before);
        let mut live = WeakRegistrySnapshot {
            weak_values: Vec::with_capacity(weak_values_capacity),
            ephemeron: Vec::with_capacity(ephemeron_capacity),
            all_weak: Vec::with_capacity(all_weak_capacity),
        };
        let mut dead = 0usize;

        let entries = std::mem::take(&mut self.weak_values)
            .into_iter()
            .chain(std::mem::take(&mut self.ephemeron))
            .chain(std::mem::take(&mut self.all_weak));
        for entry in entries {
            if !seen.insert(entry.identity()) {
                continue;
            }
            match entry.upgrade() {
                Some(strong) => {
                    match entry.list_kind() {
                        WeakListKind::WeakValues => live.weak_values.push(strong),
                        WeakListKind::Ephemeron => live.ephemeron.push(strong),
                        WeakListKind::AllWeak => live.all_weak.push(strong),
                    }
                    self.list_mut(entry.list_kind()).push(entry);
                }
                None => dead += 1,
            }
        }

        self.last_stats = WeakRegistryStats {
            tracked: tracked_before,
            snapshot_live: live.len(),
            snapshot_dead: dead,
            retained: self.len(),
            weak_values: self.weak_values.len(),
            ephemeron: self.ephemeron.len(),
            all_weak: self.all_weak.len(),
        };
        live
    }

    pub fn live_snapshot(&mut self) -> Vec<T::Strong> {
        self.live_snapshot_by_kind().into_flat()
    }

    pub fn retain_identities(&mut self, ids: &std::collections::HashSet<usize>) {
        self.weak_values
            .retain(|entry| ids.contains(&entry.identity()));
        self.ephemeron
            .retain(|entry| ids.contains(&entry.identity()));
        self.all_weak
            .retain(|entry| ids.contains(&entry.identity()));
        self.last_stats.retained = self.len();
        self.last_stats.tracked = self.len();
        self.update_cohort_stats();
    }
}

#[derive(Clone, Debug)]
pub struct FinalizerRegistry<T: FinalizerEntry> {
    pending: Vec<T>,
    to_be_finalized: Vec<T>,
    pending_reallyold: usize,
    pending_old1: usize,
    pending_survival: usize,
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct FinalizerRegistryStats {
    pub pending_young: usize,
    pub pending_old: usize,
    pub to_be_finalized_young: usize,
    pub to_be_finalized_old: usize,
    pub finobj_new: usize,
    pub finobj_survival: usize,
    pub finobj_old1: usize,
    pub finobj_reallyold: usize,
    pub finobj_minor_scan: usize,
}

impl<T: FinalizerEntry> Default for FinalizerRegistry<T> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            to_be_finalized: Vec::new(),
            pending_reallyold: 0,
            pending_old1: 0,
            pending_survival: 0,
        }
    }
}

impl<T: FinalizerEntry> FinalizerRegistry<T> {
    fn pending_new_len(&self) -> usize {
        self.pending.len().saturating_sub(
            self.pending_reallyold
                .saturating_add(self.pending_old1)
                .saturating_add(self.pending_survival),
        )
    }

    fn minor_scan_start(&self) -> usize {
        self.pending_reallyold.saturating_add(self.pending_old1)
    }

    fn debug_assert_pending_cohorts(&self) {
        debug_assert!(
            self.pending_reallyold
                .saturating_add(self.pending_old1)
                .saturating_add(self.pending_survival)
                <= self.pending.len()
        );
    }

    pub fn pending(&self) -> &[T] {
        &self.pending
    }

    pub fn pending_snapshot(&self) -> Vec<T> {
        self.pending.clone()
    }

    pub fn pending_minor_snapshot(&self) -> Vec<T> {
        self.pending[self.minor_scan_start().min(self.pending.len())..].to_vec()
    }

    pub fn to_be_finalized(&self) -> &[T] {
        &self.to_be_finalized
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn to_be_finalized_len(&self) -> usize {
        self.to_be_finalized.len()
    }

    pub fn has_to_be_finalized(&self) -> bool {
        !self.to_be_finalized.is_empty()
    }

    pub fn stats(&self) -> FinalizerRegistryStats {
        fn count_by_age<T: FinalizerEntry>(objects: &[T]) -> (usize, usize) {
            objects
                .iter()
                .fold((0usize, 0usize), |(young, old), object| {
                    if object.age().is_old() {
                        (young, old + 1)
                    } else {
                        (young + 1, old)
                    }
                })
        }
        let (pending_young, pending_old) = count_by_age(&self.pending);
        let (to_be_finalized_young, to_be_finalized_old) = count_by_age(&self.to_be_finalized);
        FinalizerRegistryStats {
            pending_young,
            pending_old,
            to_be_finalized_young,
            to_be_finalized_old,
            finobj_new: self.pending_new_len(),
            finobj_survival: self.pending_survival,
            finobj_old1: self.pending_old1,
            finobj_reallyold: self.pending_reallyold,
            finobj_minor_scan: self.pending.len().saturating_sub(self.minor_scan_start()),
        }
    }

    pub fn push_pending_unique(&mut self, object: T) -> bool {
        if object.is_finalized() {
            return false;
        }
        let id = object.identity();
        if !self.pending.iter().any(|o| o.identity() == id) {
            object.set_finalized(true);
            self.pending.push(object);
            self.debug_assert_pending_cohorts();
            true
        } else {
            false
        }
    }

    pub fn take_pending(&mut self) -> Vec<T> {
        self.pending_reallyold = 0;
        self.pending_old1 = 0;
        self.pending_survival = 0;
        std::mem::take(&mut self.pending)
    }

    fn retain_pending_not_in(&mut self, ids: &std::collections::HashSet<usize>) {
        if ids.is_empty() {
            return;
        }
        let original_reallyold = self.pending_reallyold;
        let original_old1 = self.pending_old1;
        let original_survival = self.pending_survival;
        let mut retained_reallyold = original_reallyold;
        let mut retained_old1 = original_old1;
        let mut retained_survival = original_survival;
        let mut retained = Vec::with_capacity(self.pending.len());
        for (index, object) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            if ids.contains(&object.identity()) {
                if index < original_reallyold {
                    retained_reallyold -= 1;
                } else if index < original_reallyold + original_old1 {
                    retained_old1 -= 1;
                } else if index < original_reallyold + original_old1 + original_survival {
                    retained_survival -= 1;
                }
            } else {
                retained.push(object);
            }
        }
        self.pending = retained;
        self.pending_reallyold = retained_reallyold;
        self.pending_old1 = retained_old1;
        self.pending_survival = retained_survival;
        self.debug_assert_pending_cohorts();
    }

    pub fn push_to_be_finalized(&mut self, object: T) {
        object.set_finalized(true);
        self.to_be_finalized.push(object);
    }

    fn extend_to_be_finalized(&mut self, objects: Vec<T>) -> Vec<T> {
        let drain_order: Vec<T> = objects.into_iter().rev().collect();
        for object in drain_order.iter().cloned() {
            self.push_to_be_finalized(object);
        }
        drain_order
    }

    pub fn promote_pending_to_finalized(&mut self, objects: Vec<T>) -> Vec<T> {
        if objects.is_empty() {
            return Vec::new();
        }
        let mut ids: std::collections::HashSet<usize> =
            std::collections::HashSet::with_capacity(objects.len());
        ids.extend(objects.iter().map(|object| object.identity()));
        self.retain_pending_not_in(&ids);
        self.extend_to_be_finalized(objects)
    }

    pub fn promote_all_pending_to_old(&mut self) {
        self.pending_reallyold = self.pending.len();
        self.pending_old1 = 0;
        self.pending_survival = 0;
    }

    pub fn reset_generation_boundaries(&mut self) {
        self.pending_reallyold = 0;
        self.pending_old1 = 0;
        self.pending_survival = 0;
    }

    pub fn finish_minor_collection(&mut self) {
        let new = self.pending_new_len();
        self.pending_reallyold = self.pending_reallyold.saturating_add(self.pending_old1);
        self.pending_old1 = self.pending_survival;
        self.pending_survival = new;
        self.debug_assert_pending_cohorts();
    }

    pub fn pop_to_be_finalized(&mut self) -> Option<T> {
        let object = if self.to_be_finalized.is_empty() {
            None
        } else {
            Some(self.to_be_finalized.remove(0))
        };
        if let Some(ref object) = object {
            object.set_finalized(false);
        }
        object
    }
}

/// Per-object GC metadata. Lives at the start of every `GcBox`.
#[repr(C)]
pub struct GcHeader {
    /// Hot fields read/written by the mark/sweep/barrier loops keep their
    /// own bytes — packing them measurably taxed gc-heavy workloads
    /// (recount 2026-06-10: +4% Ir on gc_pressure). The 64 -> 40 byte diet
    /// came from the COLD side instead: the diagnostics-only `type_name`
    /// fat pointer became a `Trace` method, the three cold bool flags share
    /// one byte, and the pacer size is u32. The 40 -> 24 byte diet (#113
    /// Wave 1) removed the `gray_next` grayagain link entirely — the revisit
    /// set now lives heap-side as `Heap::grayagain` (a `Vec`), leaving the
    /// header `color + age + flags + pad + size + next` (24 B on 64-bit,
    /// 16 B on wasm32).
    color: Cell<Color>,
    age: Cell<GcAge>,
    /// Cold flags, one bit each: finalized (FINALIZEDBIT — set while the
    /// object is registered in a pending/to-be-finalized list, cleared when
    /// popped for `__gc`), collected (true iff this box is linked into a
    /// heap owner list so it will be swept and its `size` refunded;
    /// `new_uncollected` boxes stay false and must never have buffer bytes
    /// charged — [`Gc::account_buffer`] no-ops), gray_listed (true while the
    /// object has an entry in the heap-side `Heap::grayagain` revisit vector).
    flags: Cell<u8>,
    /// Rough byte size charged to the pacer for this object. Starts at the
    /// `GcBox<T>` size and is adjusted in place by [`Gc::account_buffer`]
    /// when the value's owned heap buffers (table array/node Vecs) grow or
    /// shrink. Invariant: this is always exactly the amount sweep will
    /// refund to the heap's byte counter when this object is freed. `u32`:
    /// a single object cannot meaningfully exceed 4 GiB; setters saturate.
    size: Cell<u32>,
    /// Intrusive link into exactly one heap owner list.
    next: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
}

const HDR_FINALIZED: u8 = 1;
const HDR_COLLECTED: u8 = 2;
const HDR_GRAY_LISTED: u8 = 4;
/// Set on every box a `Heap` owns — both the sweepable `allocate` path and
/// the never-swept `allocate_uncollected` bootstrap path — and never on
/// detached `Gc::new_uncollected` boxes. Distinct from `HDR_COLLECTED`
/// (sweepable only): strict-guard checks need "will this box ever be freed
/// by a heap" (bootstrap boxes die in `drop_all`, so a guard-less weak
/// handle to one dangles after heap teardown), not "is it sweepable".
const HDR_HEAP_OWNED: u8 = 16;
const HDR_OLD_REVISIT_PENDING: u8 = 32;
const HDR_NEXT_REVISIT: u8 = 64;
const HDR_CYCLE_MARKED: u8 = 128;
/// Set by sweep under `LUA_RS_GC_QUARANTINE=1` instead of freeing the box.
/// Debug builds assert this bit is clear on every `Gc` dereference and on
/// every `Marker::mark_box` visit, turning use-after-sweep into a
/// deterministic panic with a backtrace (see `Heap::release_box`).
const HDR_FREED: u8 = 8;

impl GcHeader {
    fn new_white(size: usize, color: Color, flags: u8) -> Self {
        Self {
            color: Cell::new(color),
            age: Cell::new(GcAge::New),
            flags: Cell::new(flags),
            size: Cell::new(size.min(u32::MAX as usize) as u32),
            next: Cell::new(None),
        }
    }

    fn flag(&self, bit: u8) -> bool {
        self.flags.get() & bit != 0
    }

    fn set_flag(&self, bit: u8, on: bool) {
        let f = self.flags.get();
        self.flags.set(if on { f | bit } else { f & !bit });
    }

    pub fn finalized(&self) -> bool {
        self.flag(HDR_FINALIZED)
    }

    pub fn set_finalized(&self, finalized: bool) {
        self.set_flag(HDR_FINALIZED, finalized);
    }

    pub fn collected(&self) -> bool {
        self.flag(HDR_COLLECTED)
    }

    pub fn gray_listed(&self) -> bool {
        self.flag(HDR_GRAY_LISTED)
    }

    pub fn set_gray_listed(&self, listed: bool) {
        self.set_flag(HDR_GRAY_LISTED, listed);
    }

    pub fn size(&self) -> usize {
        self.size.get() as usize
    }

    pub fn set_size(&self, size: usize) {
        self.size.set(size.min(u32::MAX as usize) as u32);
    }
}

/// Compile-time header-layout pins (issue #113 W1). Unlike the `#[test]`
/// versions these are checked on *every* build for the current target, so the
/// wasm32 16 B header is guarded on a real wasm build, not only when the test
/// suite is cross-compiled. `GcHeader` is `color + age + flags + pad +
/// size(u32) + next`: 24 B on 64-bit (16 B fat `next`, align 8) / 16 B on
/// wasm32 (8 B fat `next`, align 4).
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<GcHeader>() == 24);
    assert!(std::mem::align_of::<GcHeader>() == 8);
};
#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(std::mem::size_of::<GcHeader>() == 16);
};

/// Compile-time pin on a representative `GcBox` layout (24-byte header +
/// an 8-byte payload): the header diet's byte-neutrality is only meaningful
/// if the composed box size holds too, and a `const` block checks it on
/// every real build for the target rather than only under the test suite.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<GcBox<u64>>() == 32);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<GcBox<u64>>() == 24);

/// A heap-allocated, GC-tracked value plus its header.
#[repr(C)]
pub struct GcBox<T: ?Sized> {
    header: GcHeader,
    value: T,
}

impl<T: ?Sized> GcBox<T> {
    pub fn header(&self) -> &GcHeader {
        &self.header
    }
    pub fn value(&self) -> &T {
        &self.value
    }
}

/// A GC-managed pointer. Copy + Clone (one-machine-word). Replaces `GcRef<T>`.
pub struct Gc<T: ?Sized> {
    ptr: NonNull<GcBox<T>>,
    /// Marker so `Gc<T>` is treated as if it owns `T` for variance.
    _marker: PhantomData<T>,
}

// SAFETY: Gc is just a pointer. The Cell-based interior mutability of the
// header is single-threaded (the entire Lua runtime is single-threaded), so
// no Send/Sync impls are needed and we don't provide them.
impl<T: ?Sized> Copy for Gc<T> {}
impl<T: ?Sized> Clone for Gc<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized> PartialEq for Gc<T> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(self.ptr.as_ptr(), other.ptr.as_ptr())
    }
}
impl<T: ?Sized> Eq for Gc<T> {}

impl<T: ?Sized> std::hash::Hash for Gc<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.ptr.as_ptr().hash(state)
    }
}

impl<T: ?Sized> std::fmt::Debug for Gc<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Gc({:p})", self.ptr.as_ptr())
    }
}

impl<T: Trace + 'static> Gc<T> {
    /// Allocate a `GcBox<T>` outside any heap registry: a deliberate escape
    /// hatch for the rare detached/process-lifetime case. The returned
    /// `Gc<T>` is reachable only through the caller's own retention path;
    /// without joining a heap owner list, it will never be swept (so
    /// effectively leaks until process exit — same as Rc behavior).
    pub fn new_uncollected(value: T) -> Self {
        DETACHED_ALLOCATIONS.with(|c| c.set(c.get() + 1));
        let size = std::mem::size_of::<T>();
        let boxed = Box::new(GcBox {
            header: GcHeader::new_white(size, Color::White0, 0),
            value,
        });
        Gc {
            ptr: NonNull::new(Box::into_raw(boxed)).expect("Box::into_raw is non-null"),
            _marker: PhantomData,
        }
    }

    /// Erased heap-list pointer for collector-owned intrusive bookkeeping.
    pub fn as_trace_ptr(self) -> NonNull<GcBox<dyn Trace>> {
        self.ptr
    }
}

impl<T: ?Sized> Gc<T> {
    /// Two `Gc<T>`s are identity-equal iff they point at the same box.
    pub fn ptr_eq(a: Self, b: Self) -> bool {
        std::ptr::addr_eq(a.ptr.as_ptr(), b.ptr.as_ptr())
    }

    /// Identity as a usize — usable as a hash table key for "is the *same
    /// object*" lookups.
    pub fn identity(self) -> usize {
        self.ptr.as_ptr() as *const () as usize
    }

    /// Access the underlying value. Returns `&T` so callers can read fields
    /// without taking the `Gc` apart. Interior mutability lives inside T's
    /// own fields (Cell, RefCell, etc.).
    fn as_box(&self) -> &GcBox<T> {
        // SAFETY: A Gc<T> is constructed only by allocate() or
        // new_uncollected(), both of which produce a valid GcBox. The box
        // outlives the Gc until sweep, which only frees boxes not reachable
        // from any root — so as long as this Gc is on the stack or in a
        // traced field, the box is live.
        let bx = unsafe { self.ptr.as_ref() };
        debug_assert!(
            !bx.header.flag(HDR_FREED),
            "use-after-sweep: Gc<{}> dereferenced after the collector swept it \
             (caught by LUA_RS_GC_QUARANTINE; this is a rooting bug — the object \
             was reachable by execution but not by the root trace)",
            std::any::type_name::<T>()
        );
        bx
    }

    fn header(&self) -> &GcHeader {
        &self.as_box().header
    }

    /// True iff this box is linked into a sweepable heap owner list
    /// (`HDR_COLLECTED` set) — the collector may free it during the owning
    /// heap's lifetime. Detached (`new_uncollected`) boxes and heap-owned
    /// bootstrap (`allocate_uncollected`) boxes report false.
    pub fn is_heap_tracked(self) -> bool {
        self.header().collected()
    }

    /// True iff some `Heap` will free this box — during collection
    /// (`allocate`) or at teardown in `drop_all` (`allocate_uncollected`).
    /// Only detached `Gc::new_uncollected` boxes report false. Strict-guard
    /// mode keys on this: a guard-less weak handle or dropped buffer charge
    /// is hazardous for any heap-owned box (a bootstrap box's weak handle
    /// dangles after heap teardown just the same), while the detached
    /// process-lifetime path is the sanctioned legacy behavior.
    pub fn is_heap_owned(self) -> bool {
        self.header().flag(HDR_HEAP_OWNED)
    }

    pub fn color(self) -> Color {
        self.header().color.get()
    }

    pub fn set_color(self, color: Color) {
        self.header().color.set(color);
    }

    pub fn age(self) -> GcAge {
        self.header().age.get()
    }

    pub fn set_age(self, age: GcAge) {
        self.header().age.set(age);
    }

    pub fn is_finalized(self) -> bool {
        self.header().finalized()
    }

    pub fn set_finalized(self, finalized: bool) {
        self.header().set_finalized(finalized);
    }

    /// Charge (`delta > 0`) or refund (`delta < 0`) `delta` bytes of this
    /// object's owned heap buffers against the pacer, keeping `header.size`
    /// as the single source of truth for what sweep will refund.
    ///
    /// No-op when `delta == 0` or when this box is not on a heap owner list
    /// (`collected == false`): an uncollected box is never swept, so charging
    /// it would permanently inflate the byte counter. On the collected path,
    /// `header.size` and the heap's byte counter move together, so after sweep
    /// frees this box it refunds exactly the bytes that were charged here.
    pub fn account_buffer(&self, heap: &Heap, delta: isize) {
        if delta == 0 {
            return;
        }
        let header = self.header();
        if !header.collected() {
            return;
        }
        if delta >= 0 {
            header.set_size(header.size().saturating_add(delta as usize));
        } else {
            header.set_size(header.size().saturating_sub((-delta) as usize));
        }
        heap.adjust_bytes(delta);
    }
}

impl<T: ?Sized> std::ops::Deref for Gc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.as_box().value
    }
}

impl<T: ?Sized> AsRef<T> for Gc<T> {
    fn as_ref(&self) -> &T {
        &self.as_box().value
    }
}

/// Every GC-rooted type implements `Trace` to expose its `Gc<_>` fields.
///
/// The `trace` method visits every reachable `Gc<_>` and calls
/// `Marker::mark` on it. For container fields (`Vec<LuaValue>`, etc.) call
/// `field.trace(m)` to delegate.
///
/// # Mechanical pattern
///
/// ```ignore
/// impl Trace for LuaTable {
///     fn trace(&self, m: &mut Marker) {
///         for v in self.array.iter() { v.trace(m); }
///         if let Some(mt) = self.metatable { m.mark(mt); }
///     }
/// }
/// ```
pub trait Trace {
    fn trace(&self, m: &mut Marker);

    /// Whether tracing this value can reach any outgoing `Gc` references.
    /// Leaf types (such as strings) override this to `false` so the marker
    /// blackens them inline without pushing to the gray queue.
    #[inline(always)]
    fn has_children() -> bool
    where
        Self: Sized,
    {
        true
    }

    /// Concrete Rust type name for diagnostic/testC telemetry
    /// ([`Heap::type_name_count`]). Collector behavior must not branch on
    /// this. The default covers container blanket impls, which are never
    /// GC-boxed directly; concrete runtime types override it with
    /// `std::any::type_name::<Self>()`.
    fn type_name(&self) -> &'static str {
        "unknown"
    }
}

// Common blanket impls so most container types Just Work.
impl<T: Trace> Trace for Vec<T> {
    fn trace(&self, m: &mut Marker) {
        for item in self.iter() {
            item.trace(m);
        }
    }
}

impl<T: Trace> Trace for Option<T> {
    fn trace(&self, m: &mut Marker) {
        if let Some(v) = self {
            v.trace(m);
        }
    }
}

impl<T: Trace + ?Sized> Trace for Box<T> {
    fn trace(&self, m: &mut Marker) {
        (**self).trace(m);
    }
}

impl<T: Trace + ?Sized> Trace for std::rc::Rc<T> {
    fn trace(&self, m: &mut Marker) {
        (**self).trace(m);
    }
}

impl<T: Trace> Trace for RefCell<T> {
    fn trace(&self, m: &mut Marker) {
        self.borrow().trace(m);
    }
}

/// `Gc<T>` is itself traceable: marking it forwards to the contained `T`.
impl<T: Trace + 'static> Trace for Gc<T> {
    fn trace(&self, m: &mut Marker) {
        m.mark(*self);
    }
}

// Trivially-traceable primitive types: visiting does nothing.
macro_rules! trace_noop {
    ($($t:ty),*) => {
        $(impl Trace for $t {
            fn trace(&self, _m: &mut Marker) {}
        })*
    };
}
trace_noop!(
    bool, u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, f32, f64, char, String,
    str
);

impl<T> Trace for std::marker::PhantomData<T> {
    fn trace(&self, _m: &mut Marker) {}
}

/// Diagnostic counters for the latest mark phase.
///
/// These are read-only telemetry for testC/canaries and unit tests. Collector
/// decisions must continue to use object color/age metadata, not these counts.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct MarkerStats {
    pub marked: usize,
    pub marked_young: usize,
    pub marked_old: usize,
    pub traced: usize,
    pub traced_young: usize,
    pub traced_old: usize,
}

/// Diagnostic counters for the latest sweep phase.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct SweepStats {
    pub visited: usize,
    pub visited_young: usize,
    pub visited_old: usize,
    pub revisit: usize,
    pub freed: usize,
    pub freed_bytes: usize,
}

/// Diagnostic counts for the allgc list split by generational cursors.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct AllGcCohortStats {
    pub new: usize,
    pub survival: usize,
    pub old1: usize,
    pub old: usize,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MarkerMode {
    Full,
    FullFlag,
    Minor,
    MarkOnly,
}

/// Holds the gray queue during a mark phase. Passed to `Trace::trace`.
pub struct Marker {
    gray_queue: Vec<NonNull<GcBox<dyn Trace>>>,
    cycle_marked: Vec<NonNull<GcBox<dyn Trace>>>,
    visited: IdentityHashSet,
    stats: MarkerStats,
    new_marks: usize,
    mode: MarkerMode,
}

impl Marker {
    fn new_with_capacity(mode: MarkerMode, capacity: usize) -> Self {
        let visited_cap = match mode {
            MarkerMode::MarkOnly => capacity,
            MarkerMode::Full | MarkerMode::FullFlag | MarkerMode::Minor => 0,
        };
        Self {
            gray_queue: Vec::with_capacity(256),
            cycle_marked: Vec::with_capacity(128),
            visited: IdentityHashSet::with_capacity_and_hasher(
                visited_cap,
                IdentityBuildHasher::default(),
            ),
            stats: MarkerStats::default(),
            new_marks: 0,
            mode,
        }
    }

    fn should_trace_age(&self, age: GcAge) -> bool {
        match self.mode {
            MarkerMode::Full | MarkerMode::FullFlag | MarkerMode::MarkOnly => true,
            MarkerMode::Minor => !matches!(age, GcAge::Old),
        }
    }

    /// Mark a `Gc<T>` as gray (reachable, but its outgoing edges not yet
    /// traced). Called by `Trace::trace` implementations.
    ///
    /// Deduplication uses per-object header bits in `Full` and `Minor` modes:
    /// - Collected objects in `Full` mode and young collected objects in
    ///   `Minor` mode deduplicate via `color.is_white()`.
    /// - Old collected objects in `Minor` mode and uncollected/detached boxes
    ///   deduplicate via `HDR_CYCLE_MARKED`, cleared in `recycle_marker`.
    /// Only `MarkOnly` snapshots use the `visited` hash set.
    #[inline]
    pub fn mark<T: Trace + 'static>(&mut self, gc: Gc<T>) {
        let header = gc.header();
        debug_assert!(
            !header.flag(HDR_FREED),
            "GC marker reached a quarantined (swept) object at {:#x}",
            gc.identity()
        );
        if T::has_children() {
            match self.mode {
                MarkerMode::Full => {
                    if header.collected() && !header.color.get().is_white() {
                        return;
                    }
                }
                MarkerMode::FullFlag => {
                    if (header.flags.get() & HDR_CYCLE_MARKED) != 0 {
                        return;
                    }
                }
                MarkerMode::Minor => {
                    if header.collected() {
                        let age = header.age.get();
                        if !age.is_old() {
                            if !header.color.get().is_white() {
                                return;
                            }
                        } else if matches!(age, GcAge::Old) {
                            self.stats.marked += 1;
                            self.stats.marked_old += 1;
                            return;
                        }
                    }
                }
                MarkerMode::MarkOnly => {}
            }
            let ptr: NonNull<GcBox<dyn Trace>> = gc.ptr;
            self.mark_box(ptr, header, gc.identity());
        } else {
            let ptr: NonNull<GcBox<dyn Trace>> = gc.ptr;
            self.mark_leaf(ptr, header, gc.identity());
        }
    }

    #[inline]
    fn mark_leaf(&mut self, ptr: NonNull<GcBox<dyn Trace>>, header: &GcHeader, id: usize) {
        debug_assert!(
            !header.flag(HDR_FREED),
            "GC marker reached a quarantined (swept) object at {id:#x}"
        );
        match self.mode {
            MarkerMode::Full => {
                if header.collected() {
                    if header.color.get().is_white() {
                        header.color.set(Color::Black);
                        let age = header.age.get();
                        self.stats.marked += 1;
                        self.new_marks += 1;
                        self.stats.traced += 1;
                        if age.is_old() {
                            self.stats.marked_old += 1;
                            self.stats.traced_old += 1;
                        } else {
                            self.stats.marked_young += 1;
                            self.stats.traced_young += 1;
                        }
                    }
                    return;
                }
            }
            MarkerMode::FullFlag => {
                let f = header.flags.get();
                if (f & HDR_CYCLE_MARKED) == 0 {
                    header.flags.set(f | HDR_CYCLE_MARKED);
                    if !header.collected() {
                        self.cycle_marked.push(ptr);
                    }
                    let age = header.age.get();
                    self.stats.marked += 1;
                    self.new_marks += 1;
                    self.stats.traced += 1;
                    if age.is_old() {
                        self.stats.marked_old += 1;
                        self.stats.traced_old += 1;
                    } else {
                        self.stats.marked_young += 1;
                        self.stats.traced_young += 1;
                    }
                }
                return;
            }
            MarkerMode::Minor => {
                if header.collected() {
                    let age = header.age.get();
                    if !age.is_old() {
                        if header.color.get().is_white() {
                            header.color.set(Color::Black);
                            self.stats.marked += 1;
                            self.new_marks += 1;
                            self.stats.marked_young += 1;
                            self.stats.traced += 1;
                            self.stats.traced_young += 1;
                        }
                        return;
                    }
                    if matches!(age, GcAge::Old) {
                        self.stats.marked += 1;
                        self.stats.marked_old += 1;
                        return;
                    }
                }
            }
            MarkerMode::MarkOnly => {
                self.mark_box_visited_set(ptr, header, id);
                return;
            }
        }
        let f = header.flags.get();
        if (f & HDR_CYCLE_MARKED) == 0 {
            header.flags.set(f | HDR_CYCLE_MARKED);
            self.cycle_marked.push(ptr);
            let age = header.age.get();
            self.stats.marked += 1;
            self.new_marks += 1;
            if age.is_old() {
                self.stats.marked_old += 1;
            } else {
                self.stats.marked_young += 1;
            }
            if self.should_trace_age(age) {
                header.color.set(Color::Black);
                self.stats.traced += 1;
                if age.is_old() {
                    self.stats.traced_old += 1;
                } else {
                    self.stats.traced_young += 1;
                }
            }
        }
    }

    fn mark_box(&mut self, ptr: NonNull<GcBox<dyn Trace>>, header: &GcHeader, id: usize) {
        debug_assert!(
            !header.flag(HDR_FREED),
            "GC marker reached a quarantined (swept) object at {id:#x} — a root \
             traced a stale GcRef (caught by LUA_RS_GC_QUARANTINE; bug-B class: \
             garbage slot fed into the marker)"
        );
        match self.mode {
            MarkerMode::Full => {
                if header.collected() {
                    if header.color.get().is_white() {
                        header.color.set(Color::Gray);
                        let age = header.age.get();
                        self.stats.marked += 1;
                        self.new_marks += 1;
                        if age.is_old() {
                            self.stats.marked_old += 1;
                        } else {
                            self.stats.marked_young += 1;
                        }
                        self.gray_queue.push(ptr);
                    }
                    return;
                }
            }
            MarkerMode::FullFlag => {
                let f = header.flags.get();
                if (f & HDR_CYCLE_MARKED) == 0 {
                    header.flags.set(f | HDR_CYCLE_MARKED);
                    if !header.collected() {
                        self.cycle_marked.push(ptr);
                    }
                    let age = header.age.get();
                    self.stats.marked += 1;
                    self.new_marks += 1;
                    if age.is_old() {
                        self.stats.marked_old += 1;
                    } else {
                        self.stats.marked_young += 1;
                    }
                    self.gray_queue.push(ptr);
                }
                return;
            }
            MarkerMode::Minor => {
                if header.collected() {
                    let age = header.age.get();
                    if !age.is_old() {
                        if header.color.get().is_white() {
                            header.color.set(Color::Gray);
                            self.stats.marked += 1;
                            self.new_marks += 1;
                            self.stats.marked_young += 1;
                            self.gray_queue.push(ptr);
                        }
                        return;
                    }
                    if matches!(age, GcAge::Old) {
                        self.stats.marked += 1;
                        self.stats.marked_old += 1;
                        return;
                    }
                }
            }
            MarkerMode::MarkOnly => {
                self.mark_box_visited_set(ptr, header, id);
                return;
            }
        }
        let f = header.flags.get();
        if (f & HDR_CYCLE_MARKED) == 0 {
            header.flags.set(f | HDR_CYCLE_MARKED);
            self.cycle_marked.push(ptr);
            let age = header.age.get();
            self.stats.marked += 1;
            self.new_marks += 1;
            if age.is_old() {
                self.stats.marked_old += 1;
            } else {
                self.stats.marked_young += 1;
            }
            if self.should_trace_age(age) {
                header.color.set(Color::Gray);
                self.gray_queue.push(ptr);
            }
        }
    }

    #[cold]
    fn mark_box_visited_set(
        &mut self,
        ptr: NonNull<GcBox<dyn Trace>>,
        header: &GcHeader,
        id: usize,
    ) {
        if self.visited.insert(id) {
            let age = header.age.get();
            self.stats.marked += 1;
            self.new_marks += 1;
            if age.is_old() {
                self.stats.marked_old += 1;
            } else {
                self.stats.marked_young += 1;
            }
            if self.should_trace_age(age) {
                self.gray_queue.push(ptr);
            }
        }
    }

    /// True iff `id` was recorded in the `MarkOnly` `visited` set. For normal
    /// `Full` or `Minor` cycles, use [`Self::is_marked`] or
    /// [`Self::is_marked_or_old`].
    pub fn is_visited(&self, id: usize) -> bool {
        self.visited.contains(&id)
    }

    /// True iff `gc` was reached during this mark phase.
    #[inline]
    pub fn is_marked<T: Trace + 'static>(&self, gc: Gc<T>) -> bool {
        let header = gc.header();
        match self.mode {
            MarkerMode::Full => {
                if header.collected() {
                    !header.color.get().is_white()
                } else {
                    header.flag(HDR_CYCLE_MARKED)
                }
            }
            MarkerMode::FullFlag => header.flag(HDR_CYCLE_MARKED),
            MarkerMode::Minor => {
                if header.collected() && !header.age.get().is_old() {
                    !header.color.get().is_white()
                } else {
                    header.flag(HDR_CYCLE_MARKED)
                }
            }
            MarkerMode::MarkOnly => self.visited.contains(&gc.identity()),
        }
    }

    /// True when the object was marked in this cycle, or when a minor cycle
    /// deliberately skipped an old object that the young sweep will not free.
    #[inline]
    pub fn is_marked_or_old<T: Trace + 'static>(&self, gc: Gc<T>) -> bool {
        if matches!(self.mode, MarkerMode::Minor) && gc.age().is_old() {
            return true;
        }
        self.is_marked(gc)
    }

    /// Number of objects marked so far. Used by the post-mark hook's
    /// ephemeron-convergence fixed-point loop to detect when an iteration
    /// added no new reachable objects and the loop can terminate.
    pub fn visited_count(&self) -> usize {
        self.new_marks
    }

    /// Return diagnostic counters for the current mark phase.
    pub fn stats(&self) -> MarkerStats {
        self.stats
    }

    /// Drain the gray queue, transitively marking children. Each gray box
    /// becomes black; its `Trace::trace` is called so the children it points
    /// at get pushed onto the queue. Repeats until the queue is empty.
    ///
    /// Exposed for the post-mark hook so it can run ephemeron convergence:
    /// after marking new values via [`Marker::mark`] (or `value.trace(self)`),
    /// the hook calls `drain_gray_queue` to propagate the new reachability,
    /// then re-checks for fixed-point.
    pub fn drain_gray_queue(&mut self) {
        while let Some(gray_ptr) = self.gray_queue.pop() {
            unsafe {
                let bx = gray_ptr.as_ref();
                self.stats.traced += 1;
                if bx.header.age.get().is_old() {
                    self.stats.traced_old += 1;
                } else {
                    self.stats.traced_young += 1;
                }
                if !matches!(self.mode, MarkerMode::MarkOnly | MarkerMode::FullFlag) {
                    bx.header.color.set(Color::Black);
                }
                bx.value.trace(self);
            }
        }
    }
}

/// Phases of the incremental collection cycle.
///
/// The state machine matches a simplified subset of C-Lua's `lgc.c` FSM and
/// is driven by [`Heap::incremental_step_with_post_mark`].
///
/// Transitions:
/// - `Pause` → `Propagate` (on first step: reset colors, trace roots).
/// - `Propagate` → `EnterAtomic` (when the gray queue empties).
/// - `EnterAtomic` → `Atomic` (atomic phase is about to run).
/// - `Atomic` → `SweepAllGc` (post-mark hook has run; sweep cursor is initialized).
/// - `SweepAllGc` → `SweepFinObj` (allgc sweep cursor reached the end).
/// - `SweepFinObj` → `SweepToBeFnz` (finobj sweep cursor reached the end).
/// - `SweepToBeFnz` → `SweepEnd` (tobefnz sweep cursor reached the end).
/// - `SweepEnd` → `CallFin` (finish sweep bookkeeping).
/// - `CallFin` → `Pause` (cycle is complete).
///
/// `Collecting` is kept as a compatibility alias for the old API (used by
/// `barrier`) — it means "anything but Pause."
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum GcState {
    Pause,
    Propagate,
    EnterAtomic,
    Atomic,
    SweepAllGc,
    SweepFinObj,
    SweepToBeFnz,
    SweepEnd,
    CallFin,
}

impl GcState {
    pub fn is_pause(self) -> bool {
        matches!(self, GcState::Pause)
    }
    pub fn is_propagate(self) -> bool {
        matches!(self, GcState::Propagate)
    }
    pub fn is_invariant(self) -> bool {
        matches!(
            self,
            GcState::Propagate | GcState::EnterAtomic | GcState::Atomic
        )
    }
    pub fn is_sweep(self) -> bool {
        matches!(
            self,
            GcState::SweepAllGc | GcState::SweepFinObj | GcState::SweepToBeFnz | GcState::SweepEnd
        )
    }
}

/// Outcome of one call to [`Heap::incremental_step_with_post_mark`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StepOutcome {
    /// The step finished a cycle. The heap is back at `GcState::Pause`.
    Paused,
    /// The step performed work but the cycle is not finished. Caller may
    /// step again.
    InProgress,
    /// The heap is paused (via [`Heap::pause`]) or the caller asked for zero
    /// budget while no cycle was in progress and no work was needed.
    SkippedStopped,
}

/// Work budget for one incremental step.
///
/// `remaining_work` counts down by one for each unit of work performed (one
/// gray object traced, one swept node visited, one finalizer dispatched).
/// `max_credit` caps how negative `remaining_work` may be allowed to go — a
/// step that overshoots its budget rolls the overrun into the caller's debt
/// rather than letting unbounded work happen in one call.
#[derive(Copy, Clone, Debug)]
pub struct StepBudget {
    pub remaining_work: isize,
    pub max_credit: isize,
}

impl StepBudget {
    /// Build a budget from a number of allowed work units.
    pub fn from_work(work: isize) -> Self {
        Self {
            remaining_work: work.max(1),
            max_credit: work.max(1),
        }
    }
}

/// The heap. One per `GlobalState`. Owns the intrusive allgc list of every
/// allocated `GcBox`, tracks total bytes, and runs collections.
/// Floor for the post-collection threshold. Without it, a tight
/// allocation loop drives the live set near zero, so `bytes * pause/100`
/// collapses toward zero and a full stop-the-world collection fires every
/// few allocations, re-tracing all roots each time (issue #38, GC path).
/// The floor bounds the wasted work: the collector waits until at least
/// this many bytes of garbage accumulate before collecting a small heap.
///
/// Raised from 256 KB to 1 MB once table array/node buffer bytes became
/// honestly accounted (see [`Gc::account_buffer`]): with real buffer bytes
/// flowing into the pacer, a 256 KB floor fires too eagerly on table-heavy
/// workloads, re-tracing all roots each time. 1 MB keeps the small-heap
/// over-collection guard while letting honest pressure drive the threshold.
const GC_MIN_THRESHOLD: usize = 1024 * 1024;

/// Size-class freelist parameters for single-threaded `GcBox` reuse.
/// Buckets cover 8-byte aligned sizes from 8..=128 bytes.
const FREELIST_ALIGN: usize = 8;
const FREELIST_MAX_SIZE: usize = 128;
const FREELIST_BUCKETS: usize = (FREELIST_MAX_SIZE / FREELIST_ALIGN) + 1;
const SLAB_ALIGN: usize = 64;
const SLAB_INITIAL_BYTES: usize = 16 * 1024;
const SLAB_GROW_BYTES: usize = 64 * 1024;

pub struct Heap {
    /// Head of the singly-linked allgc list (heap-owned objects not currently
    /// registered for finalization).
    head: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// Head of the singly-linked finobj list (objects registered for `__gc`).
    finobj: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// Head of the singly-linked tobefnz list (objects awaiting `__gc`).
    tobefnz: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First object that survived one minor collection. Objects before this
    /// cursor are the current nursery/new generation.
    survival: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First object that survived two minor collections. Objects from
    /// `survival` up to this cursor are the survival generation.
    old1: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First regular old object. Objects from `old1` up to this cursor became
    /// old in the previous young collection.
    reallyold: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First OLD1 object when one may appear before the `old1` cursor due to
    /// barriers aging objects in younger list segments.
    firstold1: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First survival object in the finobj list.
    finobjsur: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First old1 object in the finobj list.
    finobjold1: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// First really-old object in the finobj list.
    finobjrold: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// Total bytes allocated (sum of header sizes; rough).
    bytes: Cell<usize>,
    /// Number of currently heap-owned GC boxes across all owner lists.
    objects: Cell<usize>,
    /// White bit used for new allocations and for survivors after a sweep.
    current_white: Cell<Color>,
    /// True when some collected objects may carry `Black`/`Gray` colors
    /// (e.g. after generational promotion or minor collections), so the next
    /// full cycle must reset headers to `dead_white` instead of relying on
    /// the two-white flip alone.
    colors_dirty: Cell<bool>,
    /// True during a stop-the-world full cycle that marks via `HDR_CYCLE_MARKED`
    /// so dirty colors do not require a pre-mark header walk.
    flag_mark_cycle: Cell<bool>,
    /// True when the active stop-the-world full sweep should promote survivors
    /// directly to `Old` + `Black` in a single pass.
    promote_on_sweep: Cell<bool>,
    /// Heap-owned allocation tokens keyed by box address. Weak handles store
    /// these tokens so address reuse after sweep cannot resurrect a stale weak
    /// target.
    allocation_tokens: RefCell<IdentityHashMap<usize>>,
    /// Number of active entries in `allocation_tokens`, so sweep skips the
    /// `RefCell` borrow and hash lookup when no weak handles are live.
    allocation_token_count: Cell<usize>,
    /// Next non-zero token for a collected allocation.
    next_allocation_token: Cell<usize>,
    /// Threshold above which `step` triggers a collection.
    threshold: Cell<usize>,
    /// HARDMEMTESTS-style stress mode (env `LUA_RS_GC_STRESS=1`, read once
    /// at construction): `would_collect` fires at every checkpoint, so a
    /// collection happens at essentially every allocation boundary. Turns
    /// GC-cadence-dependent anchoring bugs (objects reachable from Rust
    /// locals but not from roots) into deterministic failures — pair with
    /// an ASAN build. Debug instrument only; never set in benchmarks.
    stress: bool,
    /// Quarantine mode (env `LUA_RS_GC_QUARANTINE=1`, read once at
    /// construction): sweep unlinks dead boxes but parks them on the
    /// `quarantined` list with `HDR_FREED` set instead of freeing, so a
    /// use-after-sweep dereference reads intact (still-allocated) memory and
    /// trips a `debug_assert` in `Gc::as_box` / `Marker::mark_box` — a
    /// deterministic Rust panic with a backtrace, no ASAN or nightly needed.
    /// All sweep accounting (byte refunds, token removal, object counts) is
    /// unchanged so collection cadence is identical to a normal run. Memory
    /// grows without bound; debug-build test instrument only — the asserts
    /// compile out in release. Pair with `LUA_RS_GC_STRESS=1`.
    quarantine: bool,
    /// Intrusive list of swept-but-not-freed boxes under quarantine mode,
    /// linked through `header.next` (unused once unlinked from the owner
    /// list). Freed for real in `drop_all`.
    quarantined: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// Intrusive list of boxes allocated via [`allocate_uncollected`](Self::allocate_uncollected)
    /// — heap-owned so `drop_all` frees them, but never linked into
    /// `head`/`finobj`/`tobefnz` so sweep never visits them (issue #249: this
    /// is what makes "never collected during the VM's life" not mean "leaked
    /// past the VM's life"). Distinct from the true process-lifetime
    /// `Gc::new_uncollected` boxes, which carry no heap reference at all
    /// (allocated before any `Heap` exists, or with no `HeapGuard` active).
    uncollected: Cell<Option<NonNull<GcBox<dyn Trace>>>>,
    /// Set once at the top of [`drop_all`](Self::drop_all) and never cleared:
    /// this heap has begun (or completed) teardown. This is the durable half
    /// of a deliberate two-state distinction with [`tearing_down`](Self::tearing_down),
    /// which is true *only* while the drain loop runs. A post-close
    /// [`allocate`](Self::allocate) / [`allocate_uncollected`](Self::allocate_uncollected)
    /// panics precisely when `closed && !tearing_down` — the signature of a
    /// [`HeapGuard`] that outlived `close()` and tried to allocate into a
    /// torn-down heap. Read through [`is_closed`](Self::is_closed).
    closed: Cell<bool>,
    /// True for the duration of the [`drop_all`](Self::drop_all) drain loop
    /// only, and the transient half of the two-state teardown distinction with
    /// [`closed`](Self::closed). Re-entrant allocation from a payload `Drop`
    /// running *inside* the drain is legitimate — drain-until-stable frees
    /// whatever a destructor allocates on a later pass — so the closed-heap
    /// allocation panic is suppressed while this is set. It re-arms the instant
    /// the final (empty) pass completes and this clears.
    tearing_down: Cell<bool>,
    /// While non-zero, [`allocate`](Self::allocate) routes through
    /// [`allocate_uncollected`](Self::allocate_uncollected) instead of the
    /// normal collectable `head` list. Raised around VM construction
    /// (`new_state()` / stdlib install), where objects may not yet be
    /// reachable from a self-consistent root set even though `paused` has
    /// already been cleared partway through — so a step triggered by
    /// allocation pressure during setup must not sweep them. A depth rather
    /// than a flag so windows nest (an outer embedding-layer window survives
    /// an inner one closing). Zero by default: a bare `Heap::new()`
    /// (low-level GC tests) allocates normally. Behind an `Rc` so
    /// [`BootstrapScope`] can decrement it without holding a heap pointer
    /// (sound even if a scope outlives its heap).
    bootstrap_depth: std::rc::Rc<Cell<usize>>,
    /// Multiplier on bytes_used to set next threshold after collection.
    pause_multiplier: Cell<usize>,
    /// State machine for the incremental collector.
    state: Cell<GcState>,
    /// If true, `step` and `barrier` are no-ops (for bootstrap before the
    /// world is consistent).
    paused: Cell<bool>,
    /// Counter of completed collections performed (for diagnostics).
    collections: Cell<usize>,
    /// Counter of completed young-generation collections.
    minor_collections: Cell<usize>,
    /// Counter of explicit stop-the-world full-collection requests.
    full_collections: Cell<usize>,
    /// Diagnostic counters from the most recently completed mark phase.
    last_mark_stats: Cell<MarkerStats>,
    /// Diagnostic counters from the most recent sweep phase.
    last_sweep_stats: Cell<SweepStats>,
    /// Heap-owned grayagain revisit set: objects young collections must
    /// revisit even if they are not reached through normal roots (OLD0/OLD1
    /// and touched old objects). Non-owning — every entry is a live sweepable
    /// box, membership is a subset of the live sweepable set, and
    /// `HDR_GRAY_LISTED` is the O(1) membership/dedup bit. Replaced the
    /// `GcHeader::gray_next` intrusive link in #113 Wave 1, shrinking every
    /// object's header by one fat pointer; the `Vec` slot exists only while
    /// an object is on the revisit list.
    grayagain: RefCell<Vec<NonNull<GcBox<dyn Trace>>>>,
    /// Capacity-recycling scratch for [`sweep_young`](Self::sweep_young)'s
    /// next-revisit builder: the buffer drained from `grayagain` last minor
    /// is cleared and parked here, then reused as the builder next minor —
    /// the two buffers swap roles each cycle, so steady-state minors
    /// allocate nothing (spec rev-3 W1 buffer-reuse requirement). Always
    /// empty outside `sweep_young`; carries no membership and no flags.
    grayagain_scratch: RefCell<Vec<NonNull<GcBox<dyn Trace>>>>,
    /// In-progress marker state for incremental cycles. `Some` between
    /// `Propagate` start and `Sweep` start; `None` otherwise.
    marker: RefCell<Option<Marker>>,
    /// Recycled mark-phase buffers (gray queue + visited set). A mark phase
    /// sizes its visited set to the live-object count (hundreds of KB);
    /// without pooling, binarytrees churned 396 such buffers for 249 MB of
    /// allocator traffic (dhat, 2026-06-10). One buffer pair is kept and
    /// reused across cycles; capacity follows the heap's high-water mark.
    marker_pool: RefCell<
        Option<(
            Vec<NonNull<GcBox<dyn Trace>>>,
            Vec<NonNull<GcBox<dyn Trace>>>,
            IdentityHashSet,
        )>,
    >,
    /// Sweep cursor. Points at the `Cell` whose `Option<NonNull>` is the
    /// "current" link being inspected during the sweep phase. Encoded as a
    /// raw pointer because the cell lives inside a `GcHeader` (Cell, not Cell<Cell>).
    /// `None` means: sweep starts from `self.head`.
    sweep_prev_next: Cell<Option<NonNull<Cell<Option<NonNull<GcBox<dyn Trace>>>>>>>,
    /// Lua 5.1 only: every userdata that has ever carried a metatable, so the
    /// collect-time finalizability scan (`luaC_separateudata`) can re-read its
    /// live metatable for a late-added `__gc`. Empty on 5.2–5.5, where
    /// finalizability is decided eagerly at `setmetatable`. Probes hold weak
    /// handles, so they never root the userdata; dead ones are pruned by
    /// [`scan_v51_finalizable`](Self::scan_v51_finalizable).
    v51_udata_roster: RefCell<Vec<std::rc::Rc<dyn Udata51Probe>>>,
    /// Intrusive per-size-class freelists for recycled `GcBox` allocations
    /// carved from `slabs` (`align == 8`, `size <= 128`, `size % 8 == 0`).
    /// Each freed block stores the next `*mut u8` pointer in its first word.
    freelist_heads: [Cell<*mut u8>; FREELIST_BUCKETS],
    /// Current bump cursor within the active slab for each size class.
    slab_bump_cur: [Cell<*mut u8>; FREELIST_BUCKETS],
    /// End cursor (exclusive) of the active slab for each size class.
    slab_bump_end: [Cell<*mut u8>; FREELIST_BUCKETS],
    /// All slab backing buffers owned by this heap; freed in `drop_all`.
    slabs: RefCell<Vec<(*mut u8, std::alloc::Layout)>>,
}

impl Heap {
    /// Construct a heap behind `Rc` — the only ownership shape the guard
    /// and weak-handle machinery accept since issue #252. Everything that
    /// needs `&Heap` gets it by deref.
    ///
    /// Do not store a clone of this `Rc` inside anything the heap itself
    /// owns (a traced value, a userdata payload): that is a reference cycle
    /// and the heap will never drop. Collector-internal bookkeeping only
    /// ever holds `Weak<Heap>` (`HeapRef`) for this reason.
    pub fn new() -> std::rc::Rc<Self> {
        Self::build(
            std::env::var_os("LUA_RS_GC_STRESS").is_some_and(|v| v == "1"),
            std::env::var_os("LUA_RS_GC_QUARANTINE").is_some_and(|v| v == "1"),
        )
    }

    /// Construct a heap with quarantine mode forced on, bypassing the
    /// `LUA_RS_GC_QUARANTINE` env var. Test-only: the use-after-sweep tripwire
    /// (the `HDR_FREED` `debug_assert` in `Gc::as_box` / `Marker::mark_box`)
    /// only fires because quarantine *parks* swept boxes instead of freeing
    /// them, so exercising it deterministically needs quarantine on for *this*
    /// heap without mutating process-global env state (which races across
    /// parallel `cargo test` threads). Used by `stale_handle_kit`.
    #[doc(hidden)]
    pub fn new_quarantined() -> std::rc::Rc<Self> {
        Self::build(false, true)
    }

    fn build(stress: bool, quarantine: bool) -> std::rc::Rc<Self> {
        std::rc::Rc::new(Self {
            head: Cell::new(None),
            finobj: Cell::new(None),
            tobefnz: Cell::new(None),
            survival: Cell::new(None),
            old1: Cell::new(None),
            reallyold: Cell::new(None),
            firstold1: Cell::new(None),
            finobjsur: Cell::new(None),
            finobjold1: Cell::new(None),
            finobjrold: Cell::new(None),
            bytes: Cell::new(0),
            objects: Cell::new(0),
            current_white: Cell::new(Color::White0),
            colors_dirty: Cell::new(false),
            flag_mark_cycle: Cell::new(false),
            promote_on_sweep: Cell::new(false),
            allocation_tokens: RefCell::new(IdentityHashMap::default()),
            allocation_token_count: Cell::new(0),
            next_allocation_token: Cell::new(1),
            threshold: Cell::new(64 * 1024), // initial threshold: 64 KB
            stress,
            quarantine,
            quarantined: Cell::new(None),
            uncollected: Cell::new(None),
            closed: Cell::new(false),
            tearing_down: Cell::new(false),
            bootstrap_depth: std::rc::Rc::new(Cell::new(0)),
            pause_multiplier: Cell::new(200), // 200% = collect when bytes 2x threshold
            state: Cell::new(GcState::Pause),
            paused: Cell::new(true), // start paused; caller enables when world is consistent
            collections: Cell::new(0),
            minor_collections: Cell::new(0),
            full_collections: Cell::new(0),
            last_mark_stats: Cell::new(MarkerStats::default()),
            last_sweep_stats: Cell::new(SweepStats::default()),
            grayagain: RefCell::new(Vec::new()),
            grayagain_scratch: RefCell::new(Vec::new()),
            marker: RefCell::new(None),
            marker_pool: RefCell::new(None),
            sweep_prev_next: Cell::new(None),
            v51_udata_roster: RefCell::new(Vec::new()),
            freelist_heads: std::array::from_fn(|_| Cell::new(std::ptr::null_mut())),
            slab_bump_cur: std::array::from_fn(|_| Cell::new(std::ptr::null_mut())),
            slab_bump_end: std::array::from_fn(|_| Cell::new(std::ptr::null_mut())),
            slabs: RefCell::new(Vec::new()),
        })
    }

    /// Enable collection. Until this is called, `step` is a no-op (so the
    /// runtime can bootstrap without prematurely freeing objects).
    pub fn unpause(&self) {
        self.paused.set(false);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.get()
    }

    /// True once [`drop_all`](Self::drop_all) has begun tearing this heap
    /// down. After this returns true, [`allocate`](Self::allocate) and
    /// [`allocate_uncollected`](Self::allocate_uncollected) panic — a
    /// [`HeapGuard`] that outlived `close()` cannot allocate into a
    /// torn-down heap — with one exception: re-entrant allocation from a
    /// destructor running inside the teardown drain itself, which the drain
    /// is designed to accept.
    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }

    /// Enter bootstrap mode: [`allocate`](Self::allocate) routes new boxes
    /// through [`allocate_uncollected`](Self::allocate_uncollected) instead of
    /// the normal collectable list until the matching
    /// [`end_bootstrap`](Self::end_bootstrap) is called. Prefer the RAII
    /// [`bootstrap_scope`](Self::bootstrap_scope) — a manual `end_bootstrap`
    /// is skipped by early returns and error paths. See the `bootstrap_depth`
    /// field doc for why this exists separately from `paused`.
    pub fn begin_bootstrap(&self) {
        self.bootstrap_depth.set(
            self.bootstrap_depth
                .get()
                .checked_add(1)
                .expect("Heap bootstrap depth overflow"),
        );
    }

    /// Leave one level of bootstrap mode; once the depth returns to zero,
    /// subsequent `allocate` calls join the normal collectable `head` list.
    pub fn end_bootstrap(&self) {
        let depth = self.bootstrap_depth.get();
        debug_assert!(depth > 0, "Heap::end_bootstrap without begin_bootstrap");
        self.bootstrap_depth.set(depth.saturating_sub(1));
    }

    pub fn is_bootstrapping(&self) -> bool {
        self.bootstrap_depth.get() != 0
    }

    /// RAII form of [`begin_bootstrap`](Self::begin_bootstrap)/
    /// [`end_bootstrap`](Self::end_bootstrap): the returned scope ends the
    /// bootstrap window when dropped, so `?`-style early exits from VM
    /// construction cannot leave the heap stuck in bootstrap mode.
    ///
    /// Safe to hold past the heap's death (see [`BootstrapScope`]).
    pub fn bootstrap_scope(&self) -> BootstrapScope {
        self.begin_bootstrap();
        BootstrapScope {
            depth: std::rc::Rc::clone(&self.bootstrap_depth),
        }
    }

    /// Guard both allocation entry points against a closed heap. Fires only
    /// when the heap is `closed` and no longer `tearing_down` — i.e. `close()`
    /// (via `drop_all`) has fully completed and a [`HeapGuard`] that outlived
    /// it is trying to allocate. Re-entrant allocation from a destructor
    /// *during* the drain sees `tearing_down` set and is allowed through,
    /// because drain-until-stable frees whatever it allocates on a later pass.
    #[cold]
    #[inline(never)]
    fn panic_closed(&self) -> ! {
        panic!("allocation into a closed heap — a HeapGuard outlived close()");
    }

    fn assert_open(&self) {
        if self.closed.get() && !self.tearing_down.get() {
            self.panic_closed();
        }
    }

    #[inline(always)]
    const fn is_slab_layout(layout: std::alloc::Layout) -> bool {
        layout.align() == FREELIST_ALIGN
            && layout.size() >= std::mem::size_of::<*mut u8>()
            && layout.size() <= FREELIST_MAX_SIZE
            && (layout.size() % FREELIST_ALIGN) == 0
    }

    #[inline]
    fn alloc_and_init_box<T, E>(
        &self,
        white: Color,
        flags: u8,
        next: Option<NonNull<GcBox<dyn Trace>>>,
        init: impl FnOnce(&mut std::mem::MaybeUninit<T>) -> Result<usize, E>,
    ) -> Result<(NonNull<GcBox<T>>, usize), E> {
        let layout = std::alloc::Layout::new::<GcBox<T>>();
        struct RawAllocGuard<'a> {
            heap: &'a Heap,
            raw: *mut u8,
            layout: std::alloc::Layout,
        }
        impl Drop for RawAllocGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: `self.raw` was carved from a slab when `is_slab_layout`
                // holds, or allocated with `self.layout` from the global allocator.
                unsafe {
                    if Heap::is_slab_layout(self.layout) {
                        let bucket = self.layout.size() / FREELIST_ALIGN;
                        *(self.raw as *mut *mut u8) = self.heap.freelist_heads[bucket].get();
                        self.heap.freelist_heads[bucket].set(self.raw);
                    } else {
                        std::alloc::dealloc(self.raw, self.layout);
                    }
                }
            }
        }
        // SAFETY: `GcBox<T>` is non-zero-sized (`GcHeader` is 16/24 bytes).
        // Slab-sized layouts pop from `freelist_heads[bucket]` or bump-carve
        // from a 64-byte-aligned slab owned by `self.slabs`; larger layouts
        // allocate from the global allocator. `RawAllocGuard` recycles or frees
        // raw storage if `init` returns `Err` or unwinds; both fields are
        // initialized before `forget(guard)`.
        unsafe {
            let raw = if Self::is_slab_layout(layout) {
                let bucket = layout.size() / FREELIST_ALIGN;
                let head = self.freelist_heads[bucket].get();
                if !head.is_null() {
                    let next_free = *(head as *const *mut u8);
                    self.freelist_heads[bucket].set(next_free);
                    head
                } else {
                    let cur = self.slab_bump_cur[bucket].get();
                    let end = self.slab_bump_end[bucket].get();
                    if cur != end {
                        self.slab_bump_cur[bucket].set(cur.add(layout.size()));
                        cur
                    } else {
                        let mut slabs = self.slabs.borrow_mut();
                        let slab_bytes = if slabs.len() < 8 {
                            SLAB_INITIAL_BYTES
                        } else {
                            SLAB_GROW_BYTES
                        };
                        let slab_layout = std::alloc::Layout::from_size_align(
                            slab_bytes,
                            SLAB_ALIGN.max(layout.align()),
                        )
                        .expect("valid slab layout");
                        let slab = std::alloc::alloc(slab_layout);
                        if slab.is_null() {
                            std::alloc::handle_alloc_error(slab_layout);
                        }
                        slabs.push((slab, slab_layout));
                        let usable = (slab_bytes / layout.size()) * layout.size();
                        self.slab_bump_cur[bucket].set(slab.add(layout.size()));
                        self.slab_bump_end[bucket].set(slab.add(usable));
                        slab
                    }
                }
            } else {
                let p = std::alloc::alloc(layout);
                if p.is_null() {
                    std::alloc::handle_alloc_error(layout);
                }
                p
            };
            let guard = RawAllocGuard {
                heap: self,
                raw,
                layout,
            };
            let box_ptr = raw as *mut GcBox<T>;
            let val_slot = &mut *(std::ptr::addr_of_mut!((*box_ptr).value)
                as *mut std::mem::MaybeUninit<T>);
            let extra_bytes = init(val_slot)?;
            let size = std::mem::size_of::<GcBox<T>>().saturating_add(extra_bytes);
            std::ptr::addr_of_mut!((*box_ptr).header).write(GcHeader {
                color: Cell::new(white),
                age: Cell::new(GcAge::New),
                flags: Cell::new(flags),
                size: Cell::new(size.min(u32::MAX as usize) as u32),
                next: Cell::new(next),
            });
            std::mem::forget(guard);
            Ok((NonNull::new_unchecked(box_ptr), size))
        }
    }

    /// Allocate a new `GcBox<T>` and prepend it to the allgc chain. While
    /// [`is_bootstrapping`](Self::is_bootstrapping) is true, delegates to
    /// [`allocate_uncollected`](Self::allocate_uncollected) instead.
    #[inline(never)]
    pub fn allocate<T: Trace + 'static>(&self, value: T) -> Gc<T> {
        self.allocate_with_extra(value, 0)
    }

    /// Allocate a new `GcBox<T>` and charge `extra_bytes` of pre-allocated
    /// owned buffers against the pacer in one step.
    #[inline(never)]
    pub fn allocate_with_extra<T: Trace + 'static>(&self, value: T, extra_bytes: usize) -> Gc<T> {
        match self.try_allocate_init::<T, std::convert::Infallible>(|slot| {
            slot.write(value);
            Ok(extra_bytes)
        }) {
            Ok(gc) => gc,
            Err(never) => match never {},
        }
    }

    /// Allocate a `GcBox<T>` and construct `T` directly into the heap slot via
    /// `init`, avoiding stack staging copies. `init` returns any extra backing
    /// buffer bytes to charge alongside `size_of::<GcBox<T>>()`.
    #[inline]
    pub fn try_allocate_init<T: Trace + 'static, E>(
        &self,
        init: impl FnOnce(&mut std::mem::MaybeUninit<T>) -> Result<usize, E>,
    ) -> Result<Gc<T>, E> {
        if self.closed.get() && !self.tearing_down.get() {
            self.panic_closed();
        }
        if self.is_bootstrapping() {
            return self.try_allocate_uncollected_init(init);
        }
        let (ptr, size) = self.alloc_and_init_box(
            self.current_white.get(),
            HDR_COLLECTED | HDR_HEAP_OWNED,
            self.head.get(),
            init,
        )?;
        let dyn_ptr: NonNull<GcBox<dyn Trace>> = ptr;
        self.head.set(Some(dyn_ptr));
        self.bytes.set(self.bytes.get() + size);
        self.objects.set(self.objects.get() + 1);
        Ok(Gc {
            ptr,
            _marker: PhantomData,
        })
    }

    #[cold]
    #[inline(never)]
    fn try_allocate_uncollected_init<T: Trace + 'static, E>(
        &self,
        init: impl FnOnce(&mut std::mem::MaybeUninit<T>) -> Result<usize, E>,
    ) -> Result<Gc<T>, E> {
        self.assert_open();
        let (ptr, _) = self.alloc_and_init_box(
            self.current_white.get(),
            HDR_HEAP_OWNED,
            self.uncollected.get(),
            init,
        )?;
        let dyn_ptr: NonNull<GcBox<dyn Trace>> = ptr;
        self.uncollected.set(Some(dyn_ptr));
        Ok(Gc {
            ptr,
            _marker: PhantomData,
        })
    }

    /// Allocate a `GcBox<T>` owned by this heap but linked onto neither
    /// `head`, `finobj`, nor `tobefnz` — sweep never visits it, so it is
    /// never collected while the heap is alive (matching `Gc::new_uncollected`
    /// semantics for permanent roots), but it *is* linked onto the heap's
    /// `uncollected` list, so [`drop_all`](Self::drop_all) frees it when the
    /// heap shuts down instead of leaking it past the heap's lifetime.
    ///
    /// Does not charge `bytes`/`objects` — those drive collection pacing and
    /// diagnostics for the collectable set; an object that sweep never visits
    /// would inflate them permanently.
    #[cold]
    #[inline(never)]
    pub fn allocate_uncollected<T: Trace + 'static>(&self, value: T) -> Gc<T> {
        match self.try_allocate_uncollected_init::<T, std::convert::Infallible>(|slot| {
            slot.write(value);
            Ok(0)
        }) {
            Ok(gc) => gc,
            Err(never) => match never {},
        }
    }

    /// Bytes currently retained by GC-tracked objects (rough estimate).
    pub fn bytes_used(&self) -> usize {
        self.bytes.get()
    }

    /// Adjust the heap's pacer byte counter by a signed delta, saturating at
    /// zero. Used by [`Gc::account_buffer`] to charge or refund the bytes of
    /// an object's owned heap buffers (table array/node Vecs) so collections
    /// fire at honest memory pressure rather than only on header sizes.
    pub fn adjust_bytes(&self, delta: isize) {
        if delta >= 0 {
            self.bytes
                .set(self.bytes.get().saturating_add(delta as usize));
        } else {
            self.bytes
                .set(self.bytes.get().saturating_sub((-delta) as usize));
        }
    }

    /// Current collection threshold in bytes. When `bytes_used() >= threshold_bytes()`,
    /// the next `step()` will run a full collection (unless paused). Used by
    /// callers that want to short-circuit expensive prep work (e.g. snapshotting
    /// weak tables / pending finalizers) when no collection will actually fire.
    pub fn threshold_bytes(&self) -> usize {
        self.threshold.get()
    }

    /// Override the next automatic collection threshold.
    ///
    /// The VM uses this when Lua-level GC pacing (`GCdebt`, minor-debt, and
    /// pause-debt calculations) has already computed a byte threshold from the
    /// collector-owned live-byte counter.
    pub fn set_threshold_bytes(&self, threshold: usize) {
        self.threshold.set(threshold.max(1));
    }

    /// Cheap predicate: would a `step()` actually do work? Equivalent to
    /// `!paused && bytes_used() >= threshold_bytes()`. Callers that build
    /// snapshot state before invoking the heap should gate on this. Always
    /// false once the heap is closed (see [`collection_inert`](Self::collection_inert)).
    pub fn would_collect(&self) -> bool {
        if self.collection_inert() {
            return false;
        }
        if self.stress {
            return true;
        }
        self.bytes.get() >= self.threshold.get()
    }

    /// True when every collection entry point must be a no-op: the heap is
    /// paused, or it is `closed` (teardown has begun or completed). The
    /// closed arm is load-bearing for teardown soundness (issue #260 codex
    /// round 2, finding 1): a destructor running inside the `drop_all` drain
    /// can invoke a collection, and `sweep_young` re-installs grayagain
    /// entries via `replace_grayagain` — pointers a later drain pass frees,
    /// recreating the second-`drop_all` use-after-free that gating only the
    /// barrier path was meant to prevent. No collection may ever run on a
    /// closed heap; every public collect/step/mark entry checks this.
    fn collection_inert(&self) -> bool {
        self.paused.get() || self.closed.get()
    }

    pub fn collections(&self) -> usize {
        self.collections.get()
    }

    pub fn minor_collections(&self) -> usize {
        self.minor_collections.get()
    }

    pub fn full_collections(&self) -> usize {
        self.full_collections.get()
    }

    pub fn last_mark_stats(&self) -> MarkerStats {
        self.last_mark_stats.get()
    }

    pub fn last_sweep_stats(&self) -> SweepStats {
        self.last_sweep_stats.get()
    }

    pub fn allgc_cohort_stats(&self) -> AllGcCohortStats {
        let survival = self.survival.get();
        let old1 = self.old1.get();
        let reallyold = self.reallyold.get();
        let mut stats = AllGcCohortStats::default();
        let mut cursor = self.head.get();
        let mut seen = IdentityHashSet::default();
        let mut cohort = 0u8;
        while let Some(ptr) = cursor {
            let id = ptr.as_ptr() as *const () as usize;
            if !seen.insert(id) {
                break;
            }
            if Some(ptr) == reallyold {
                cohort = 3;
            } else if Some(ptr) == old1 {
                cohort = 2;
            } else if Some(ptr) == survival {
                cohort = 1;
            }
            match cohort {
                0 => stats.new += 1,
                1 => stats.survival += 1,
                2 => stats.old1 += 1,
                _ => stats.old += 1,
            }
            cursor = self.header_from_ptr(ptr).next.get();
        }
        stats
    }

    fn next_token(&self) -> usize {
        let token = self.next_allocation_token.get().max(1);
        let next = token.checked_add(1).unwrap_or(1).max(1);
        self.next_allocation_token.set(next);
        token
    }

    fn current_white(&self) -> Color {
        self.current_white.get()
    }

    fn other_white(&self) -> Color {
        self.current_white.get().other_white()
    }

    fn flip_current_white(&self) {
        self.current_white.set(self.other_white());
    }

    fn for_each_list_header(
        &self,
        head: Option<NonNull<GcBox<dyn Trace>>>,
        f: &mut impl FnMut(&GcHeader),
    ) {
        let mut cursor = head;
        while let Some(ptr) = cursor {
            let header = self.header_from_ptr(ptr);
            cursor = header.next.get();
            f(header);
        }
    }

    fn for_each_header(&self, mut f: impl FnMut(&GcHeader)) {
        self.for_each_list_header(self.head.get(), &mut f);
        self.for_each_list_header(self.finobj.get(), &mut f);
        self.for_each_list_header(self.tobefnz.get(), &mut f);
    }

    fn header_from_ptr<'a>(&'a self, ptr: NonNull<GcBox<dyn Trace>>) -> &'a GcHeader {
        unsafe { &(*ptr.as_ptr()).header }
    }

    /// The single point where a swept box leaves the heap. The caller must
    /// already have unlinked `ptr` from its owner list and settled all
    /// accounting (byte refund, token removal, object count). Under
    /// quarantine mode the box is poisoned and parked instead of freed, so
    /// later use-after-sweep dereferences hit intact memory and the
    /// `HDR_FREED` debug asserts instead of undefined behavior.
    ///
    /// A gray-listed box is dropped from grayagain here, before its header is
    /// freed (or, under quarantine, before it is parked with `HDR_FREED`): this
    /// is the one place a box actually leaves the heap, so it is the single
    /// point that enforces "a freed/parked box never lingers in grayagain"
    /// (issue #263). Cross-list moves do NOT free and so no longer touch
    /// grayagain — an object moved off `allgc` keeps its revisit obligation, as
    /// in C where the gray `gclist` link is orthogonal to the owner chain. The
    /// teardown drain (`drop_all`) clears grayagain wholesale up front and frees
    /// via `drop_list`, so it does not rely on this path.
    fn release_box(&self, ptr: NonNull<GcBox<dyn Trace>>) {
        if self.header_from_ptr(ptr).gray_listed() {
            self.unlink_grayagain(ptr);
        }
        if self.quarantine {
            let header = self.header_from_ptr(ptr);
            header.set_flag(HDR_FREED, true);
            header.next.set(self.quarantined.get());
            self.quarantined.set(Some(ptr));
        } else {
            // SAFETY: the caller unlinked `ptr` from its owner list, so no
            // heap chain reaches it. We drop `GcBox<dyn Trace>` in place and
            // recycle slab-backed storage onto the matching size-class freelist
            // or deallocate non-slab storage through the global allocator.
            unsafe {
                let layout = std::alloc::Layout::for_value(ptr.as_ref());
                std::ptr::drop_in_place(ptr.as_ptr());
                let raw = ptr.as_ptr() as *mut u8;
                if Self::is_slab_layout(layout) {
                    let bucket = layout.size() / FREELIST_ALIGN;
                    *(raw as *mut *mut u8) = self.freelist_heads[bucket].get();
                    self.freelist_heads[bucket].set(raw);
                } else {
                    std::alloc::dealloc(raw, layout);
                }
            }
        }
    }

    pub fn clear_generation_cursors(&self) {
        self.survival.set(None);
        self.old1.set(None);
        self.reallyold.set(None);
        self.firstold1.set(None);
        self.finobjsur.set(None);
        self.finobjold1.set(None);
        self.finobjrold.set(None);
        self.clear_grayagain();
    }

    fn set_all_cursors_to_head(&self) {
        let head = self.head.get();
        self.survival.set(head);
        self.old1.set(head);
        self.reallyold.set(head);
        self.firstold1.set(None);
        let finobj = self.finobj.get();
        self.finobjsur.set(finobj);
        self.finobjold1.set(finobj);
        self.finobjrold.set(finobj);
        self.clear_grayagain();
    }

    /// Advance every generational cursor that points at `removed` to `next`
    /// when `removed` leaves its owner list. This is the analog of C's
    /// `correctpointers` (`lgc.c`): it fixes only the list-position cursors and
    /// deliberately does NOT touch gray-list membership. In upstream Lua the
    /// gray link is a separate `gclist` field, so a cross-list move
    /// (`luaC_checkfinalizer`, `udata2finalize`) leaves an object's grayagain
    /// membership intact; membership is reconciled during collection by
    /// `correctgraylist` and dropped for real only when the box is freed.
    /// Grayagain removal therefore belongs to the free/park path (`release_box`)
    /// — see issue #263: deleting the entry here freed reachable young children
    /// whose only revisit root was a transitional object being moved.
    fn correct_generation_pointers(
        &self,
        removed: NonNull<GcBox<dyn Trace>>,
        next: Option<NonNull<GcBox<dyn Trace>>>,
    ) {
        if self.survival.get() == Some(removed) {
            self.survival.set(next);
        }
        if self.old1.get() == Some(removed) {
            self.old1.set(next);
        }
        if self.reallyold.get() == Some(removed) {
            self.reallyold.set(next);
        }
        if self.firstold1.get() == Some(removed) {
            self.firstold1.set(next);
        }
        if self.finobjsur.get() == Some(removed) {
            self.finobjsur.set(next);
        }
        if self.finobjold1.get() == Some(removed) {
            self.finobjold1.set(next);
        }
        if self.finobjrold.get() == Some(removed) {
            self.finobjrold.set(next);
        }
    }

    fn unlink_from_list(
        &self,
        list: &Cell<Option<NonNull<GcBox<dyn Trace>>>>,
        ptr: NonNull<GcBox<dyn Trace>>,
    ) -> bool {
        let mut prev_cell = list;
        loop {
            let Some(current) = prev_cell.get() else {
                return false;
            };
            let header = self.header_from_ptr(current);
            let next = header.next.get();
            if std::ptr::addr_eq(current.as_ptr(), ptr.as_ptr()) {
                prev_cell.set(next);
                let prev_next_ptr = NonNull::from(prev_cell);
                let removed_next_ptr = NonNull::from(&self.header_from_ptr(ptr).next);
                if self.sweep_prev_next.get() == Some(removed_next_ptr) {
                    self.sweep_prev_next.set(Some(prev_next_ptr));
                }
                self.correct_generation_pointers(ptr, next);
                header.next.set(None);
                return true;
            }
            prev_cell = &header.next;
        }
    }

    fn link_to_head(
        &self,
        list: &Cell<Option<NonNull<GcBox<dyn Trace>>>>,
        ptr: NonNull<GcBox<dyn Trace>>,
    ) {
        let header = self.header_from_ptr(ptr);
        header.next.set(list.get());
        list.set(Some(ptr));
    }

    fn link_to_tail(
        &self,
        list: &Cell<Option<NonNull<GcBox<dyn Trace>>>>,
        ptr: NonNull<GcBox<dyn Trace>>,
    ) {
        let mut last_cell = list;
        loop {
            let Some(current) = last_cell.get() else {
                let header = self.header_from_ptr(ptr);
                header.next.set(None);
                last_cell.set(Some(ptr));
                return;
            };
            last_cell = &self.header_from_ptr(current).next;
        }
    }

    pub fn move_allgc_to_finobj(&self, ptr: NonNull<GcBox<dyn Trace>>) -> bool {
        let header = self.header_from_ptr(ptr);
        if !header.collected() {
            return false;
        }
        if !self.unlink_from_list(&self.head, ptr) {
            return false;
        }
        if self.state.get().is_sweep() {
            header.color.set(self.current_white());
        }
        self.link_to_head(&self.finobj, ptr);
        true
    }

    pub fn move_finobj_to_tobefnz(&self, ptr: NonNull<GcBox<dyn Trace>>) -> bool {
        if !self.unlink_from_list(&self.finobj, ptr) {
            return false;
        }
        self.link_to_tail(&self.tobefnz, ptr);
        true
    }

    pub fn move_tobefnz_to_allgc(&self, ptr: NonNull<GcBox<dyn Trace>>) -> bool {
        let header = self.header_from_ptr(ptr);
        if !self.unlink_from_list(&self.tobefnz, ptr) {
            return false;
        }
        if self.state.get().is_sweep() {
            header.color.set(self.current_white());
        }
        self.link_to_head(&self.head, ptr);
        if header.age.get() == GcAge::Old1 {
            self.firstold1.set(Some(ptr));
        }
        true
    }

    /// Append `ptr` to the grayagain revisit set. `HDR_GRAY_LISTED` is the
    /// O(1) dedup guard: an already-listed object is a no-op, so the set never
    /// holds a duplicate (`grayagain_links_object_once` pins this). Tail-append
    /// replaces the intrusive list's prepend; the two consumers are
    /// order-insensitive (see `mark_minor_revisit_objects` / `sweep_young`).
    ///
    /// Inert once the heap is `closed`: no collection can ever run again on a
    /// closed heap, so the revisit obligation is void — and accepting entries
    /// would be a use-after-free factory. A destructor running inside the
    /// teardown drain can fire a generational barrier on a box it just
    /// allocated; a later drain pass frees that box, and if the pointer had
    /// been recorded here a second `drop_all` (or `Heap::drop` after an
    /// explicit close) would dereference the freed header in
    /// `clear_grayagain`. This is the single grayagain entry point (both
    /// generational barriers route through it), so gating it here covers
    /// every barrier path.
    fn remember_minor_revisit(&self, ptr: NonNull<GcBox<dyn Trace>>) {
        if self.closed.get() {
            return;
        }
        let header = self.header_from_ptr(ptr);
        if header.gray_listed() {
            return;
        }
        header.set_gray_listed(true);
        self.grayagain.borrow_mut().push(ptr);
    }

    /// Re-mark every grayagain entry at the start of a minor mark. Marking is
    /// idempotent and deduped by `Marker::visited`, so iteration order affects
    /// only gray-queue push order, not the reachability fixed point. The short
    /// immutable borrow is safe: `Marker::mark_box` never re-enters grayagain.
    fn mark_minor_revisit_objects(&self, marker: &mut Marker) {
        let grayagain = self.grayagain.borrow();
        for &ptr in grayagain.iter() {
            let header = self.header_from_ptr(ptr);
            let id = ptr.as_ptr() as *const () as usize;
            marker.mark_box(ptr, header, id);
        }
    }

    /// Empty the grayagain set, clearing each entry's `HDR_GRAY_LISTED` bit.
    /// `Vec::clear` retains capacity so the buffer is recycled across cycles.
    fn clear_grayagain(&self) {
        let mut grayagain = self.grayagain.borrow_mut();
        for &ptr in grayagain.iter() {
            self.header_from_ptr(ptr).set_gray_listed(false);
        }
        grayagain.clear();
    }

    /// Drain the grayagain set to an owned `Vec`, clearing `HDR_GRAY_LISTED`
    /// and setting `HDR_OLD_REVISIT_PENDING` so `sweep_young` can track which
    /// entries were already visited during the list sweep without a hash set
    /// or binary search.
    fn take_grayagain_for_sweep(&self) -> Vec<NonNull<GcBox<dyn Trace>>> {
        let objects = std::mem::take(&mut *self.grayagain.borrow_mut());
        for &ptr in &objects {
            let header = self.header_from_ptr(ptr);
            let f = header.flags.get();
            header
                .flags
                .set((f & !HDR_GRAY_LISTED) | HDR_OLD_REVISIT_PENDING);
        }
        objects
    }

    /// Replace the grayagain set with `objects`, swapping `HDR_NEXT_REVISIT`
    /// to `HDR_GRAY_LISTED`.
    fn install_next_grayagain(&self, objects: Vec<NonNull<GcBox<dyn Trace>>>) {
        self.clear_grayagain();
        for &ptr in &objects {
            let header = self.header_from_ptr(ptr);
            let f = header.flags.get();
            header.flags.set((f & !HDR_NEXT_REVISIT) | HDR_GRAY_LISTED);
        }
        *self.grayagain.borrow_mut() = objects;
    }

    /// Remove `removed` from the grayagain set and clear its flag. Called from
    /// `release_box` when a gray-listed box is freed (full-sweep or young-sweep)
    /// or parked under quarantine — the only situations where a grayagain entry
    /// must not outlive its box. Cross-list moves do NOT call this: a moved
    /// object keeps its revisit obligation (issue #263). Order-preserving
    /// `retain`; the borrow is dropped before the box can be freed.
    fn unlink_grayagain(&self, removed: NonNull<GcBox<dyn Trace>>) {
        self.header_from_ptr(removed).set_gray_listed(false);
        self.grayagain
            .borrow_mut()
            .retain(|ptr| !std::ptr::addr_eq(ptr.as_ptr(), removed.as_ptr()));
    }

    /// Number of objects on the grayagain revisit set. Flag-dedup guarantees
    /// no duplicates, so this equals the intrusive list's old walk count
    /// (`grayagain_links_object_once` pins it). Read by lua-cli telemetry.
    pub fn grayagain_count(&self) -> usize {
        self.grayagain.borrow().len()
    }

    /// Record a userdata in the Lua 5.1 collect-time finalizability roster.
    ///
    /// Called by the VM for every userdata that receives a metatable on 5.1.
    /// The probe holds a weak handle, so the roster never roots the userdata.
    /// No-op for the collector beyond storage; the VM reads metatables and
    /// registers finalizers via [`scan_v51_finalizable`](Self::scan_v51_finalizable).
    pub fn register_v51_udata(&self, probe: std::rc::Rc<dyn Udata51Probe>) {
        self.v51_udata_roster.borrow_mut().push(probe);
    }

    /// Drain the Lua 5.1 finalizability roster of dead entries and return the
    /// still-live probes for the VM to inspect.
    ///
    /// Mirrors the enumeration half of C 5.1 `luaC_separateudata`: the VM
    /// caller then reads each probe's live metatable for `__gc` and registers
    /// the finalizable ones. Dead probes (their userdata already swept) are
    /// dropped here so the roster stays bounded. The returned probes are kept
    /// in the roster too (still live), so an already-finalized userdata that
    /// outlives its `__gc` is naturally pruned on a later scan once swept.
    pub fn scan_v51_finalizable(&self) -> Vec<std::rc::Rc<dyn Udata51Probe>> {
        let mut roster = self.v51_udata_roster.borrow_mut();
        roster.retain(|probe| probe.is_alive());
        roster.clone()
    }

    /// Return the current heap token for an allocation identity, or `None` when
    /// the identity was never registered or has since been swept.
    ///
    /// Registration is lazy: tokens are minted at weak-handle creation
    /// ([`register_allocation_token`](Self::register_allocation_token)), not at
    /// allocation, so an object that was never weak-referenced reports `None`
    /// here even while live.
    pub fn allocation_token(&self, identity: usize) -> Option<usize> {
        self.allocation_tokens.borrow().get(&identity).copied()
    }

    /// Register `identity` in the weak-handle validation table, returning its
    /// token (get-or-insert against the monotonic counter).
    ///
    /// This is the lazy half of weak-handle validation. The hot allocation path
    /// no longer touches `allocation_tokens`; instead a token is minted the
    /// first time an object is downgraded to a weak handle, which is the only
    /// moment the token is ever consumed.
    ///
    /// Correctness: every valid weak handle calls this at creation while holding
    /// a strong reference, so the object is provably live at registration. A
    /// later [`contains_allocation`](Self::contains_allocation) returning false
    /// for an absent identity therefore means "swept" exactly as the eager
    /// scheme did — sweep removes the entry when it frees the box. The monotonic
    /// counter never reissues a token, so when the allocator reuses an address
    /// (a freed identity re-registered by a fresh object) the new token differs
    /// from any stale handle's, preventing address reuse from resurrecting a
    /// dead handle. Objects that are never weak-referenced never enter the map.
    ///
    /// On a `closed` heap this refuses to mint: it returns 0 — a value
    /// [`next_token`](Self::next_token) never issues, so it can never
    /// validate — without touching the map. A downgrade of a stale `GcRef`
    /// after close would otherwise re-register the freed box's address and
    /// resurrect it as an upgradable weak target.
    pub fn register_allocation_token(&self, identity: usize) -> usize {
        if self.closed.get() {
            return 0;
        }
        let mut tokens = self.allocation_tokens.borrow_mut();
        if let Some(token) = tokens.get(&identity) {
            return *token;
        }
        let token = self.next_token();
        tokens.insert(identity, token);
        self.allocation_token_count
            .set(self.allocation_token_count.get() + 1);
        token
    }

    #[inline(always)]
    fn remove_allocation_token(&self, identity: usize) {
        let count = self.allocation_token_count.get();
        if count == 0 {
            return;
        }
        if self.allocation_tokens.borrow_mut().remove(&identity).is_some() {
            self.allocation_token_count.set(count - 1);
        }
    }

    /// Return true when `identity` still names the same heap allocation.
    ///
    /// The token check prevents allocator address reuse from making a stale
    /// weak handle look live again. Unconditionally false once the heap is
    /// `closed`: every box is freed (or about to be, mid-drain), so no weak
    /// handle may upgrade regardless of what the token map transiently holds.
    pub fn contains_allocation(&self, identity: usize, token: usize) -> bool {
        if self.closed.get() {
            return false;
        }
        self.allocation_token(identity) == Some(token)
    }

    /// Forward write barrier: invoked when `parent` (already-traced black
    /// object) gains a new reference to `child`. To preserve the tri-color
    /// invariant ("no black points to white"), we mark the child gray
    /// immediately. Cheap: one branch + maybe one queue push.
    ///
    /// During incremental mode this prevents the marking phase from missing
    /// the new edge. In current stop-the-world mode it's still correct (a
    /// no-op when the collection is idle), so call sites can be wired now
    /// and the incremental upgrade is mechanical later.
    pub fn barrier<P, C>(&self, parent: Gc<P>, child: Gc<C>)
    where
        P: Trace + 'static,
        C: Trace + 'static,
    {
        if self.paused.get() || self.state.get().is_pause() {
            return;
        }
        if parent.header().color.get() != Color::Black {
            return;
        }
        if !child.header().color.get().is_white() {
            return;
        }
        child.header().color.set(Color::Gray);
        if let Ok(mut m_opt) = self.marker.try_borrow_mut() {
            if let Some(m) = m_opt.as_mut() {
                let ptr: NonNull<GcBox<dyn Trace>> = child.ptr;
                m.gray_queue.push(ptr);
                m.stats.marked += 1;
                if child.header().age.get().is_old() {
                    m.stats.marked_old += 1;
                } else {
                    m.stats.marked_young += 1;
                }
                if !child.header().collected() {
                    let f = child.header().flags.get();
                    if (f & HDR_CYCLE_MARKED) == 0 {
                        child.header().flags.set(f | HDR_CYCLE_MARKED);
                        m.cycle_marked.push(ptr);
                    }
                }
            }
        }
    }

    /// Backward barrier: if a black object receives a reference to a white
    /// child, gray the parent so the in-progress cycle will rescan it.
    pub fn barrier_back<P, C>(&self, parent: Gc<P>, child: Gc<C>)
    where
        P: Trace + 'static,
        C: Trace + 'static,
    {
        if self.paused.get() || self.state.get().is_pause() {
            return;
        }
        if parent.header().color.get() != Color::Black {
            return;
        }
        if !child.header().color.get().is_white() {
            return;
        }
        parent.header().color.set(Color::Gray);
        if let Ok(mut m_opt) = self.marker.try_borrow_mut() {
            if let Some(m) = m_opt.as_mut() {
                let ptr: NonNull<GcBox<dyn Trace>> = parent.ptr;
                m.gray_queue.push(ptr);
                if !parent.header().collected() {
                    let f = parent.header().flags.get();
                    if (f & HDR_CYCLE_MARKED) == 0 {
                        parent.header().flags.set(f | HDR_CYCLE_MARKED);
                        m.cycle_marked.push(ptr);
                    }
                }
            }
        }
    }

    /// Generational forward barrier: if an old object receives a reference to a
    /// young object, the child cannot jump directly to OLD because it may still
    /// point at younger objects. Lua marks it OLD0 so later young collections
    /// advance it through OLD1 to OLD.
    pub fn generational_forward_barrier<P, C>(&self, parent: Gc<P>, child: Gc<C>)
    where
        P: Trace + 'static,
        C: Trace + 'static,
    {
        if parent.age().is_old() && !child.age().is_old() {
            child.set_age(GcAge::Old0);
            let ptr: NonNull<GcBox<dyn Trace>> = child.ptr;
            self.remember_minor_revisit(ptr);
        }
        self.barrier(parent, child);
    }

    /// Generational backward barrier: an old object that now points to a young
    /// object is revisited by the next young collection. This mirrors
    /// `luaC_barrierback_`'s age transition to TOUCHED1.
    pub fn generational_backward_barrier<P>(&self, parent: Gc<P>)
    where
        P: Trace + 'static,
    {
        if parent.age().is_old() {
            parent.set_color(Color::Gray);
            parent.set_age(GcAge::Touched1);
            let ptr: NonNull<GcBox<dyn Trace>> = parent.ptr;
            self.remember_minor_revisit(ptr);
        }
    }

    /// Possibly run a collection. Trigger: bytes_used > threshold.
    /// Caller passes the root set (the runtime — typically `GlobalState`
    /// implementing `Trace`).
    pub fn step(&self, roots: &dyn Trace) {
        self.step_with_post_mark(roots, |_: &mut Marker| {});
    }

    /// Like [`step`] but invokes a `post_mark` hook when a collection
    /// actually fires (threshold reached). Hook is a no-op on the
    /// short-circuit path. The runtime uses this to bridge weak-table
    /// pruning into implicit GC steps fired from inside the VM loop.
    pub fn step_with_post_mark<F: FnMut(&mut Marker)>(&self, roots: &dyn Trace, post_mark: F) {
        if self.collection_inert() {
            return;
        }
        if !self.stress && self.bytes.get() < self.threshold.get() {
            return;
        }
        self.full_collect_with_post_mark(roots, post_mark);
    }

    /// Stop-the-world full collect. Marks every reachable object from
    /// `roots`, then sweeps white (unreachable) boxes from the heap owner lists.
    pub fn full_collect(&self, roots: &dyn Trace) {
        self.full_collect_with_post_mark(roots, |_: &mut Marker| {});
    }

    /// Run only the mark/atomic hook portion of a collection, without sweeping.
    ///
    /// This is used by runtimes that need an atomic reachability snapshot for
    /// weak-table cleanup while they are deliberately avoiding object freeing.
    pub fn mark_only_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        mut post_mark: F,
    ) {
        if self.collection_inert() {
            return;
        }
        let mut marker = self.marker_from_pool(MarkerMode::MarkOnly);
        roots.trace(&mut marker);
        marker.drain_gray_queue();
        post_mark(&mut marker);
        marker.drain_gray_queue();
        self.last_mark_stats.set(marker.stats());
        self.recycle_marker(marker);
    }

    /// Metadata transition used when entering generational mode after a full
    /// mark: all currently live objects become old.
    pub fn promote_all_to_old(&self) {
        self.for_each_header(|header| {
            header.age.set(GcAge::Old);
            header.color.set(Color::Black);
        });
        self.colors_dirty.set(true);
        self.set_all_cursors_to_head();
    }

    /// Metadata transition used when returning to incremental mode: Lua clears
    /// age information and treats all objects as new again.
    pub fn reset_all_ages(&self) {
        let current_white = self.current_white();
        self.for_each_header(|header| {
            header.age.set(GcAge::New);
            header.color.set(current_white);
        });
        self.colors_dirty.set(false);
        self.clear_generation_cursors();
    }

    /// Run a complete young-generation collection.
    ///
    /// This is the first generational path: it uses the normal root tracer for
    /// correctness, then limits sweep/freeing to young objects. Later work can
    /// replace the full root traversal with cohort-list traversal without
    /// changing the age/sweep contract introduced here.
    pub fn minor_collect_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        mut post_mark: F,
    ) {
        if self.collection_inert() {
            return;
        }
        if !self.state.get().is_pause() {
            self.abort_cycle();
        }

        self.state.set(GcState::Propagate);
        let mut marker = self.marker_from_pool(MarkerMode::Minor);
        self.last_sweep_stats.set(SweepStats::default());
        self.mark_minor_revisit_objects(&mut marker);
        roots.trace(&mut marker);
        marker.drain_gray_queue();

        self.state.set(GcState::EnterAtomic);
        self.state.set(GcState::Atomic);
        post_mark(&mut marker);
        marker.drain_gray_queue();
        self.last_mark_stats.set(marker.stats());
        self.recycle_marker(marker);

        self.state.set(GcState::SweepAllGc);
        self.sweep_young();
        self.colors_dirty.set(true);
        self.recycle_marker_cell();
        self.sweep_prev_next.set(None);
        self.state.set(GcState::Pause);
        self.collections.set(self.collections.get() + 1);
        self.minor_collections.set(self.minor_collections.get() + 1);
    }

    /// Stop-the-world full collect with a post-mark hook.
    ///
    /// Internally drives the incremental state machine to completion with
    /// an unbounded budget — equivalent to repeatedly calling
    /// [`incremental_step_with_post_mark`] until it returns `Paused`. The
    /// post-mark hook is invoked exactly once, during the atomic transition.
    pub fn full_collect_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        post_mark: F,
    ) {
        self.full_collect_stop_the_world(roots, post_mark, false);
    }

    /// Stop-the-world full collect that promotes every survivor directly to
    /// `GcAge::Old` + `Color::Black` during the sweep pass, avoiding separate
    /// pre-reset and post-promotion heap walks during generational major cycles.
    pub fn full_collect_and_promote_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        post_mark: F,
    ) {
        self.full_collect_stop_the_world(roots, post_mark, true);
    }

    fn full_collect_stop_the_world<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        mut post_mark: F,
        promote_survivors: bool,
    ) {
        if self.collection_inert() {
            return;
        }
        if !self.state.get().is_pause() {
            self.abort_cycle();
        }
        self.full_collections.set(self.full_collections.get() + 1);
        let use_flag_mark = self.colors_dirty.get() || promote_survivors;
        if use_flag_mark {
            self.clear_generation_cursors();
        }
        self.flag_mark_cycle.set(use_flag_mark);
        self.promote_on_sweep.set(promote_survivors);
        let unlimited = StepBudget {
            remaining_work: isize::MAX,
            max_credit: isize::MAX,
        };
        loop {
            let outcome = self.incremental_step_with_post_mark(roots, unlimited, &mut post_mark);
            if matches!(outcome, StepOutcome::Paused | StepOutcome::SkippedStopped) {
                break;
            }
        }
    }

    /// Run one budgeted step of the incremental collector.
    ///
    /// The state machine advances `Pause → Propagate → EnterAtomic → Atomic →
    /// SweepAllGc → SweepFinObj → SweepToBeFnz → SweepEnd → CallFin → Pause`.
    /// Each phase consumes budget; the call returns when the budget runs out
    /// or the cycle reaches `Pause`. The `post_mark`
    /// hook is invoked exactly once per cycle, during the `Atomic`
    /// transition (after the initial gray-queue drain, before sweep starts).
    ///
    /// Returns:
    /// - [`StepOutcome::Paused`] — the cycle completed.
    /// - [`StepOutcome::InProgress`] — budget exhausted before the cycle
    ///   finished; caller may step again.
    /// - [`StepOutcome::SkippedStopped`] — heap is paused; nothing happened.
    pub fn incremental_step_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        mut budget: StepBudget,
        mut post_mark: F,
    ) -> StepOutcome {
        if self.collection_inert() {
            return StepOutcome::SkippedStopped;
        }
        self.run_budgeted(roots, &mut budget, &mut post_mark);
        if self.state.get().is_pause() {
            StepOutcome::Paused
        } else {
            StepOutcome::InProgress
        }
    }

    fn run_budgeted(
        &self,
        roots: &dyn Trace,
        budget: &mut StepBudget,
        post_mark: &mut dyn FnMut(&mut Marker),
    ) -> bool {
        self.run_budgeted_until(roots, budget, post_mark, None)
    }

    fn run_budgeted_until(
        &self,
        roots: &dyn Trace,
        budget: &mut StepBudget,
        post_mark: &mut dyn FnMut(&mut Marker),
        stop_at: Option<GcState>,
    ) -> bool {
        let mut did_work = false;
        loop {
            if stop_at == Some(self.state.get()) {
                return did_work;
            }
            if budget.remaining_work <= -budget.max_credit {
                return did_work;
            }
            match self.state.get() {
                GcState::Pause => {
                    self.start_cycle(roots);
                    self.state.set(GcState::Propagate);
                    budget.remaining_work -= 1;
                    did_work = true;
                    if stop_at == Some(GcState::Propagate) {
                        return did_work;
                    }
                }
                GcState::Propagate => {
                    let work = self.drain_gray_budgeted(budget.remaining_work.max(1));
                    budget.remaining_work -= work as isize;
                    did_work = did_work || work > 0;
                    let empty = {
                        let m = self.marker.borrow();
                        m.as_ref().map(|m| m.gray_queue.is_empty()).unwrap_or(true)
                    };
                    if empty {
                        self.state.set(GcState::EnterAtomic);
                        if stop_at == Some(GcState::EnterAtomic) {
                            return did_work;
                        }
                    } else if budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::EnterAtomic => {
                    self.state.set(GcState::Atomic);
                    budget.remaining_work -= 1;
                    did_work = true;
                    if stop_at == Some(GcState::Atomic) || budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::Atomic => {
                    self.run_atomic(post_mark);
                    self.state.set(GcState::SweepAllGc);
                    budget.remaining_work -= 1;
                    did_work = true;
                    if stop_at == Some(GcState::SweepAllGc) {
                        return did_work;
                    }
                }
                GcState::SweepAllGc => {
                    let work = self.sweep_budgeted(budget.remaining_work.max(1));
                    budget.remaining_work -= work as isize;
                    did_work = did_work || work > 0;
                    if self.sweep_prev_next.get().is_none() {
                        self.state.set(GcState::SweepFinObj);
                        self.sweep_prev_next.set(Some(NonNull::from(&self.finobj)));
                        if stop_at == Some(GcState::SweepFinObj) {
                            return did_work;
                        }
                    } else if budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::SweepFinObj => {
                    let work = self.sweep_budgeted(budget.remaining_work.max(1));
                    budget.remaining_work -= work as isize;
                    did_work = did_work || work > 0;
                    if self.sweep_prev_next.get().is_none() {
                        self.state.set(GcState::SweepToBeFnz);
                        self.sweep_prev_next.set(Some(NonNull::from(&self.tobefnz)));
                        if stop_at == Some(GcState::SweepToBeFnz) {
                            return did_work;
                        }
                    } else if budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::SweepToBeFnz => {
                    let work = self.sweep_budgeted(budget.remaining_work.max(1));
                    budget.remaining_work -= work as isize;
                    did_work = did_work || work > 0;
                    if self.sweep_prev_next.get().is_none() {
                        self.state.set(GcState::SweepEnd);
                        if stop_at == Some(GcState::SweepEnd) {
                            return did_work;
                        }
                    } else if budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::SweepEnd => {
                    self.state.set(GcState::CallFin);
                    budget.remaining_work -= 1;
                    did_work = true;
                    if stop_at == Some(GcState::CallFin) || budget.remaining_work <= 0 {
                        return did_work;
                    }
                }
                GcState::CallFin => {
                    self.finish_cycle();
                    self.state.set(GcState::Pause);
                    if stop_at == Some(GcState::Pause) {
                        return did_work;
                    }
                    return did_work;
                }
            }
        }
    }

    /// Drive an incremental cycle until `target` is entered, stopping before any
    /// subsequent phase work. Intended for testC-style inspection of mid-cycle
    /// color/barrier invariants; normal collector pacing uses
    /// [`Self::incremental_step_with_post_mark`].
    pub fn incremental_run_until_state_with_post_mark<F: FnMut(&mut Marker)>(
        &self,
        roots: &dyn Trace,
        target: GcState,
        max_work: isize,
        mut post_mark: F,
    ) -> StepOutcome {
        if self.collection_inert() {
            return StepOutcome::SkippedStopped;
        }
        let work = max_work.max(1);
        let mut budget = StepBudget {
            remaining_work: work,
            max_credit: work,
        };
        self.run_budgeted_until(roots, &mut budget, &mut post_mark, Some(target));
        if self.state.get().is_pause() {
            StepOutcome::Paused
        } else {
            StepOutcome::InProgress
        }
    }

    /// Take the pooled mark buffers (or build fresh ones sized to the live
    /// set). Pair with [`Heap::recycle_marker`] when the mark phase ends.
    fn marker_from_pool(&self, mode: MarkerMode) -> Marker {
        match self.marker_pool.borrow_mut().take() {
            Some((gray_queue, cycle_marked, visited)) => Marker {
                gray_queue,
                cycle_marked,
                visited,
                stats: MarkerStats::default(),
                new_marks: 0,
                mode,
            },
            None => Marker::new_with_capacity(mode, self.objects.get()),
        }
    }

    fn recycle_marker(&self, marker: Marker) {
        let Marker {
            mut gray_queue,
            mut cycle_marked,
            mut visited,
            ..
        } = marker;
        for &ptr in &cycle_marked {
            let header = self.header_from_ptr(ptr);
            let f = header.flags.get();
            header.flags.set(f & !HDR_CYCLE_MARKED);
        }
        cycle_marked.clear();
        gray_queue.clear();
        if !visited.is_empty() {
            visited.clear();
        }
        *self.marker_pool.borrow_mut() = Some((gray_queue, cycle_marked, visited));
    }

    fn recycle_marker_cell(&self) {
        if let Some(marker) = self.marker.borrow_mut().take() {
            self.recycle_marker(marker);
        }
    }

    fn start_cycle(&self, roots: &dyn Trace) {
        self.flip_current_white();
        let mode = if self.flag_mark_cycle.get() {
            MarkerMode::FullFlag
        } else {
            if self.colors_dirty.get() {
                let dead_white = self.other_white();
                self.for_each_header(|header| {
                    header.color.set(dead_white);
                });
                self.colors_dirty.set(false);
            }
            MarkerMode::Full
        };
        let mut marker = self.marker_from_pool(mode);
        roots.trace(&mut marker);
        *self.marker.borrow_mut() = Some(marker);
        self.sweep_prev_next.set(None);
    }

    fn drain_gray_budgeted(&self, max_units: isize) -> usize {
        let mut m_opt = self.marker.borrow_mut();
        let marker = match m_opt.as_mut() {
            Some(m) => m,
            None => return 0,
        };
        let mut work = 0usize;
        let mut budget = max_units;
        while budget > 0 {
            let next = match marker.gray_queue.pop() {
                Some(p) => p,
                None => break,
            };
            let traced_before = marker.stats.traced;
            unsafe {
                let bx = next.as_ref();
                marker.stats.traced += 1;
                if bx.header.age.get().is_old() {
                    marker.stats.traced_old += 1;
                } else {
                    marker.stats.traced_young += 1;
                }
                if !matches!(marker.mode, MarkerMode::FullFlag) {
                    bx.header.color.set(Color::Black);
                }
                bx.value.trace(marker);
            }
            let delta = marker.stats.traced - traced_before;
            work += delta;
            budget -= delta as isize;
        }
        work
    }

    fn run_atomic(&self, post_mark: &mut dyn FnMut(&mut Marker)) {
        let mut m_opt = self.marker.borrow_mut();
        if let Some(marker) = m_opt.as_mut() {
            marker.drain_gray_queue();
            post_mark(marker);
            marker.drain_gray_queue();
        }
        self.sweep_prev_next.set(Some(NonNull::from(&self.head)));
        self.last_sweep_stats.set(SweepStats::default());
    }

    #[inline(always)]
    fn read_link_cell(
        &self,
        cell_ptr: NonNull<Cell<Option<NonNull<GcBox<dyn Trace>>>>>,
    ) -> Option<NonNull<GcBox<dyn Trace>>> {
        unsafe { cell_ptr.as_ref().get() }
    }

    fn sweep_budgeted(&self, max_units: isize) -> usize {
        let mut work = 0usize;
        let mut budget = max_units;
        let mut freed_bytes = 0usize;
        let mut freed_count = 0usize;
        let mut visited_young = 0usize;
        let mut visited_old = 0usize;
        let current_white = self.current_white();
        let dead_white = self.other_white();
        let flag_mark = self.flag_mark_cycle.get();
        let promote = self.promote_on_sweep.get();
        let mut prev_next_ptr = match self.sweep_prev_next.get() {
            Some(p) => p,
            None => return 0,
        };
        let mut finished = false;
        while budget > 0 {
            let prev_cell = unsafe { prev_next_ptr.as_ref() };
            let cursor = prev_cell.get();
            let ptr = match cursor {
                Some(p) => p,
                None => {
                    finished = true;
                    break;
                }
            };
            let header = self.header_from_ptr(ptr);
            let next = header.next.get();
            let age = header.age.get();
            if age.is_old() {
                visited_old += 1;
            } else {
                visited_young += 1;
            }
            let is_dead = if flag_mark {
                (header.flags.get() & HDR_CYCLE_MARKED) == 0
            } else {
                header.color.get() == dead_white
            };
            if is_dead {
                prev_cell.set(next);
                let size = header.size();
                freed_bytes += size;
                freed_count += 1;
                if !flag_mark {
                    self.correct_generation_pointers(ptr, next);
                }
                self.remove_allocation_token(ptr.as_ptr() as *const () as usize);
                self.release_box(ptr);
            } else {
                if flag_mark {
                    header.flags.set(header.flags.get() & !HDR_CYCLE_MARKED);
                }
                if promote {
                    header.age.set(GcAge::Old);
                    header.color.set(Color::Black);
                } else if flag_mark {
                    header.age.set(GcAge::New);
                    header.color.set(current_white);
                } else if matches!(header.color.get(), Color::Black | Color::Gray) {
                    header.color.set(current_white);
                }
                prev_next_ptr = NonNull::from(&header.next);
            }
            work += 1;
            budget -= 1;
        }
        self.sweep_prev_next
            .set(if finished { None } else { Some(prev_next_ptr) });
        if freed_count > 0 {
            self.objects
                .set(self.objects.get().saturating_sub(freed_count));
        }
        if freed_bytes > 0 {
            self.bytes.set(self.bytes.get().saturating_sub(freed_bytes));
        }
        let visited = visited_young + visited_old;
        if visited > 0 {
            let mut total = self.last_sweep_stats.get();
            total.visited += visited;
            total.visited_young += visited_young;
            total.visited_old += visited_old;
            total.freed += freed_count;
            total.freed_bytes += freed_bytes;
            self.last_sweep_stats.set(total);
        }
        work
    }

    #[inline(always)]
    fn push_next_revisit(
        next_revisit: &mut Vec<NonNull<GcBox<dyn Trace>>>,
        header: &GcHeader,
        ptr: NonNull<GcBox<dyn Trace>>,
        age: GcAge,
    ) {
        if matches!(
            age,
            GcAge::Old0 | GcAge::Old1 | GcAge::Touched1 | GcAge::Touched2
        ) {
            let f = header.flags.get();
            if (f & HDR_NEXT_REVISIT) == 0 {
                header.flags.set(f | HDR_NEXT_REVISIT);
                next_revisit.push(ptr);
            }
        }
    }

    fn sweep_young_range(
        &self,
        mut prev_next_ptr: NonNull<Cell<Option<NonNull<GcBox<dyn Trace>>>>>,
        limit: Option<NonNull<GcBox<dyn Trace>>>,
        next_revisit: &mut Vec<NonNull<GcBox<dyn Trace>>>,
        firstold1: &mut Option<NonNull<GcBox<dyn Trace>>>,
        freed_bytes: &mut usize,
        stats: &mut SweepStats,
    ) -> NonNull<Cell<Option<NonNull<GcBox<dyn Trace>>>>> {
        let current_white = self.current_white();
        let limit_addr = match limit {
            Some(p) => p.as_ptr() as *const () as usize,
            None => 0,
        };
        let mut visited_young = 0usize;
        let mut visited_old = 0usize;
        let mut freed_count = 0usize;
        let mut freed_bytes_local = 0usize;
        let mut prev_cell = unsafe { prev_next_ptr.as_ref() };
        let mut cur = prev_cell.get();
        let mut prev_dirty = false;
        while let Some(ptr) = cur {
            let ptr_addr = ptr.as_ptr() as *const () as usize;
            if ptr_addr == limit_addr {
                break;
            }
            let header = self.header_from_ptr(ptr);
            let next = header.next.get();
            let age = header.age.get();
            let flags = header.flags.get();
            if (flags & HDR_OLD_REVISIT_PENDING) != 0 {
                header.flags.set(flags & !HDR_OLD_REVISIT_PENDING);
            }
            if age.is_old() {
                visited_old += 1;
            } else {
                visited_young += 1;
            }
            let color = header.color.get();
            if color.is_white() && !age.is_old() {
                cur = next;
                prev_dirty = true;
                let size = header.size();
                freed_bytes_local += size;
                freed_count += 1;
                self.remove_allocation_token(ptr_addr);
                self.release_box(ptr);
                continue;
            }
            if prev_dirty {
                prev_cell.set(Some(ptr));
                prev_dirty = false;
            }

            if !color.is_white() {
                let next_age = age.next_after_minor();
                header.age.set(next_age);
                if next_age == GcAge::Old1 && firstold1.is_none() {
                    *firstold1 = Some(ptr);
                }
                match age {
                    GcAge::New => header.color.set(current_white),
                    GcAge::Touched1 | GcAge::Touched2 => header.color.set(Color::Black),
                    _ => {}
                }
                Self::push_next_revisit(next_revisit, header, ptr, next_age);
            }
            prev_next_ptr = NonNull::from(&header.next);
            prev_cell = &header.next;
            cur = next;
        }
        if prev_dirty {
            prev_cell.set(cur);
        }
        if freed_count > 0 {
            self.objects
                .set(self.objects.get().saturating_sub(freed_count));
            *freed_bytes += freed_bytes_local;
            stats.freed += freed_count;
            stats.freed_bytes += freed_bytes_local;
        }
        stats.visited += visited_young + visited_old;
        stats.visited_young += visited_young;
        stats.visited_old += visited_old;
        prev_next_ptr
    }

    fn sweep_young(&self) {
        let mut freed_bytes = 0usize;
        let mut next_revisit = std::mem::take(&mut *self.grayagain_scratch.borrow_mut());
        debug_assert!(next_revisit.is_empty(), "grayagain scratch must be parked empty");
        let mut firstold1 = None;
        let mut stats = SweepStats::default();
        let old_revisit = self.take_grayagain_for_sweep();
        let survival = self.survival.get();
        let old1 = self.old1.get();

        let psurvival = self.sweep_young_range(
            NonNull::from(&self.head),
            survival,
            &mut next_revisit,
            &mut firstold1,
            &mut freed_bytes,
            &mut stats,
        );
        self.sweep_young_range(
            psurvival,
            old1,
            &mut next_revisit,
            &mut firstold1,
            &mut freed_bytes,
            &mut stats,
        );
        let new_old1 = self.read_link_cell(psurvival);
        let new_reallyold = old1;

        let finobjsur = self.finobjsur.get();
        let finobjold1 = self.finobjold1.get();
        let mut dummy_firstold1 = None;
        let pfinobjsur = self.sweep_young_range(
            NonNull::from(&self.finobj),
            finobjsur,
            &mut next_revisit,
            &mut dummy_firstold1,
            &mut freed_bytes,
            &mut stats,
        );
        self.sweep_young_range(
            pfinobjsur,
            finobjold1,
            &mut next_revisit,
            &mut dummy_firstold1,
            &mut freed_bytes,
            &mut stats,
        );
        let new_finobjold1 = self.read_link_cell(pfinobjsur);
        let new_finobjrold = finobjold1;

        self.sweep_young_range(
            NonNull::from(&self.tobefnz),
            None,
            &mut next_revisit,
            &mut dummy_firstold1,
            &mut freed_bytes,
            &mut stats,
        );

        for &ptr in &old_revisit {
            let header = self.header_from_ptr(ptr);
            let flags = header.flags.get();
            if (flags & HDR_OLD_REVISIT_PENDING) == 0 {
                continue;
            }
            header.flags.set(flags & !HDR_OLD_REVISIT_PENDING);
            stats.revisit += 1;
            if header.color.get().is_white() {
                continue;
            }
            let age = header.age.get();
            let next_age = age.next_after_minor();
            header.age.set(next_age);
            if next_age == GcAge::Old1 && firstold1.is_none() {
                firstold1 = Some(ptr);
            }
            if matches!(age, GcAge::Touched1 | GcAge::Touched2) {
                header.color.set(Color::Black);
            }
            Self::push_next_revisit(&mut next_revisit, header, ptr, next_age);
        }

        if freed_bytes > 0 {
            self.bytes.set(self.bytes.get().saturating_sub(freed_bytes));
        }
        let mut recycled = old_revisit;
        recycled.clear();
        *self.grayagain_scratch.borrow_mut() = recycled;
        self.install_next_grayagain(next_revisit);
        self.reallyold.set(new_reallyold);
        self.old1.set(new_old1);
        self.survival.set(self.head.get());
        self.firstold1.set(firstold1);
        self.finobjrold.set(new_finobjrold);
        self.finobjold1.set(new_finobjold1);
        self.finobjsur.set(self.finobj.get());
        self.last_sweep_stats.set(stats);
    }

    fn finish_cycle(&self) {
        let stats = self
            .marker
            .borrow()
            .as_ref()
            .map(|marker| marker.stats())
            .unwrap_or_default();
        self.last_mark_stats.set(stats);
        self.recycle_marker_cell();
        self.sweep_prev_next.set(None);
        let promoted = self.promote_on_sweep.replace(false);
        let flag_mark = self.flag_mark_cycle.replace(false);
        if promoted {
            self.colors_dirty.set(true);
            self.set_all_cursors_to_head();
        } else if flag_mark {
            self.colors_dirty.set(false);
            self.clear_generation_cursors();
        }
        let next = self.bytes.get().saturating_mul(self.pause_multiplier.get()) / 100;
        self.threshold.set(next.max(GC_MIN_THRESHOLD));
        self.collections.set(self.collections.get() + 1);
    }

    /// Finish an idle `CallFin` phase after the runtime has drained any
    /// pending to-be-finalized objects.
    pub fn finish_callfin_phase(&self) -> bool {
        if self.state.get() != GcState::CallFin {
            return false;
        }
        self.finish_cycle();
        self.state.set(GcState::Pause);
        true
    }

    fn abort_cycle(&self) {
        if !self.state.get().is_pause() {
            self.recycle_marker_cell();
            self.sweep_prev_next.set(None);
            self.promote_on_sweep.set(false);
            let flag_mark = self.flag_mark_cycle.replace(false);
            let current_white = self.current_white();
            self.for_each_header(|header| {
                header.color.set(current_white);
                if flag_mark {
                    header.flags.set(header.flags.get() & !HDR_CYCLE_MARKED);
                }
            });
            self.colors_dirty.set(false);
            self.state.set(GcState::Pause);
        }
    }

    /// Returns the current state of the incremental collector.
    pub fn gc_state(&self) -> GcState {
        self.state.get()
    }

    /// Approximate number of live GC boxes across all heap owner lists.
    pub fn allgc_count(&self) -> usize {
        self.objects.get()
    }

    /// Count live allgc objects whose concrete Rust type name matches
    /// `predicate`. This is diagnostic/testC telemetry only; collector logic
    /// must not depend on Rust type names.
    pub fn type_name_count(&self, mut predicate: impl FnMut(&'static str) -> bool) -> usize {
        let mut count = 0usize;
        for head in [self.head.get(), self.finobj.get(), self.tobefnz.get()] {
            let mut cursor = head;
            while let Some(ptr) = cursor {
                let bx = unsafe { ptr.as_ref() };
                cursor = bx.header.next.get();
                if predicate(bx.value().type_name()) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Drop every allocation, ignoring reachability. Called at shutdown
    /// (`Heap::drop`, and the VM's `close_state` / `free_all_objects`).
    ///
    /// **Drain until stable.** A single pass over the owner lists is not
    /// enough: a payload `Drop` may itself allocate — a `GcRef::new` in a
    /// destructor relinks a fresh box onto `head` (or onto `uncollected`
    /// inside a bootstrap window) — and that box would be stranded on a
    /// just-emptied list and leaked outright if the walk were `Heap::drop`'s
    /// own. So this loops over every owner list until a full pass frees
    /// nothing, then zeroes accounting.
    ///
    /// `closed` is set at the top and never cleared; `tearing_down` is held
    /// across the loop so those re-entrant allocations are accepted rather
    /// than panicking against the now-closed heap, and re-arms the panic once
    /// the loop settles. Grayagain is emptied and its flags cleared (via
    /// [`clear_generation_cursors`](Self::clear_generation_cursors)) before any
    /// free, preserving the pre-existing ordering.
    ///
    /// **Nonconvergence is a panic, in every build.** A destructor that
    /// allocates a new box on every pass would spin this loop forever; after
    /// 10,000 passes the loop panics naming that cause. An unconditional
    /// panic is deliberate — a silent infinite hang inside `close()` in a
    /// release build is strictly worse than a loud failure.
    ///
    /// **Panic safety.** `tearing_down` is restored by an RAII guard, so a
    /// panicking destructor (or the pass-cap panic) leaves the heap `closed`
    /// with the closed-heap allocation panic correctly re-armed, never stuck
    /// in a state that accepts allocations forever. A destructor that panics
    /// mid-teardown does, however, leak the not-yet-freed remainder of the
    /// list chain being drained: the local cursor into that chain dies with
    /// the unwinding frame. Panicking in `Drop` is programmer error; the
    /// guarantee kept here is that the heap's state machine stays sound, not
    /// that a panicking destructor is leak-free.
    ///
    /// After this returns, every outstanding `Gc<T>` is dangling — callers
    /// must ensure no `Gc<T>` outlives the `Heap`. **Any** operation that
    /// dereferences a pre-close `Gc`/`GcRef` after this returns — deref,
    /// `downgrade` header reads, `account_buffer` — is use-after-free,
    /// exactly as it always was after `Heap::drop`; close does not widen or
    /// narrow that contract, it only makes the free deterministic. Note the
    /// quarantine caveat: `LUA_RS_GC_QUARANTINE=1` catches use-after-*sweep*
    /// while the heap lives, but this teardown drains the quarantined list
    /// and frees its boxes for real — post-close stale dereferences have no
    /// `HDR_FREED` tripwire left to hit. The VM's own close paths
    /// cannot hit this (`free_all_objects` clears every registry that holds
    /// handles); giving boxes a checkable owner identity at `downgrade` time
    /// is the #252-follow-up ownership redesign, out of scope here.
    ///
    /// **Internal capability (issue #267 residual).** This takes `&self`, so
    /// nothing in the type system stops purely-safe code from calling it while a
    /// `Gc`/`&T` is still live. The deref-free no-guard guards (#267) do not
    /// touch this case — closing it needs an API-shape change (exclusive/`&mut`
    /// teardown or an access guard instead of `&T`) or slot-indexed handles
    /// (spec option B), tracked as the follow-up. This is safe only under the
    /// guard/rooting discipline the VM enforces internally; `Heap`/`drop_all`
    /// are **not** part of omniLua's public embedding surface (the `omnilua`
    /// facade drives teardown by dropping a rooted `Lua` handle and does not
    /// re-export `Heap`). This doc is a legibility note, not a safety boundary —
    /// direct `lua-gc` dependents own the invariant themselves.
    pub fn drop_all(&self) {
        /// Restores `tearing_down` on scope exit — including panic unwind —
        /// but only for the outermost `drop_all` frame (`armed`), so a
        /// re-entrant `drop_all` from inside a payload `Drop` cannot clear
        /// the flag out from under the outer drain.
        struct TearingDownReset<'a> {
            flag: &'a Cell<bool>,
            armed: bool,
        }
        impl Drop for TearingDownReset<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.flag.set(false);
                }
            }
        }

        self.closed.set(true);
        let _reset = TearingDownReset {
            armed: !self.tearing_down.replace(true),
            flag: &self.tearing_down,
        };
        self.recycle_marker_cell();
        self.sweep_prev_next.set(None);
        self.clear_generation_cursors();
        self.state.set(GcState::Pause);
        self.allocation_tokens.borrow_mut().clear();
        self.allocation_token_count.set(0);

        let mut passes = 0usize;
        loop {
            let mut freed_any = false;
            freed_any |= self.drop_list(&self.head);
            freed_any |= self.drop_list(&self.finobj);
            freed_any |= self.drop_list(&self.tobefnz);
            freed_any |= self.drop_list(&self.quarantined);
            freed_any |= self.drop_list(&self.uncollected);
            if !freed_any {
                break;
            }
            passes = passes.saturating_add(1);
            if passes >= 10_000 {
                panic!(
                    "Heap::drop_all did not converge after 10000 passes — a \
                     nonconvergent destructor is allocating a new GC box on \
                     every teardown pass"
                );
            }
        }

        self.drain_freelists();
        self.allocation_tokens.borrow_mut().clear();
        self.allocation_token_count.set(0);
        self.bytes.set(0);
        self.objects.set(0);
    }

    fn drain_freelists(&self) {
        for bucket in 1..FREELIST_BUCKETS {
            self.freelist_heads[bucket].set(std::ptr::null_mut());
            self.slab_bump_cur[bucket].set(std::ptr::null_mut());
            self.slab_bump_end[bucket].set(std::ptr::null_mut());
        }
        let slabs = std::mem::take(&mut *self.slabs.borrow_mut());
        // SAFETY: every `(ptr, layout)` in `slabs` was allocated from the
        // global allocator in `alloc_and_init_box`, and every box carved from
        // these slabs has already been dropped in `drop_all`.
        unsafe {
            for (ptr, layout) in slabs {
                std::alloc::dealloc(ptr, layout);
            }
        }
    }

    /// Free every box on one owner list, returning whether any box was freed.
    /// A payload `Drop` run here may relink a fresh box onto this same list
    /// head; `next` is read before the drop so the local walk is unaffected,
    /// and the fresh box is caught by a later drain pass in [`drop_all`](Self::drop_all).
    fn drop_list(&self, list: &Cell<Option<NonNull<GcBox<dyn Trace>>>>) -> bool {
        let mut cursor = list.get();
        list.set(None);
        let mut freed = false;
        while let Some(ptr) = cursor {
            freed = true;
            // SAFETY: same chain invariant as full_collect's sweep. Slab-sized
            // boxes are dropped in place and their backing slabs are freed in
            // `drain_freelists`; non-slab boxes are deallocated directly.
            let next = unsafe {
                let next = (*ptr.as_ptr()).header.next.get();
                let layout = std::alloc::Layout::for_value(ptr.as_ref());
                std::ptr::drop_in_place(ptr.as_ptr());
                if !Self::is_slab_layout(layout) {
                    std::alloc::dealloc(ptr.as_ptr() as *mut u8, layout);
                }
                next
            };
            cursor = next;
        }
        freed
    }
}

/// Last-resort teardown when the final `Rc<Heap>` drops without an explicit
/// close. Runs the same drain as [`Heap::drop_all`], but with one contract
/// difference callers must know: no `HeapGuard` can be active for *this*
/// heap here — the `Rc` is mid-destruction, so there is no sound handle to
/// push (do not try to smuggle one in). A payload destructor that allocates
/// via `GcRef::new` during a plain unguarded `Heap::drop` therefore panics
/// loudly with the #253 no-guard message instead of allocating into a dying
/// heap. The supported deterministic-teardown path for VM heaps is
/// state-level close (`close_state` → `free_all_objects`), which pushes the
/// guard around the drain so such destructors work.
impl Drop for Heap {
    fn drop(&mut self) {
        self.drop_all();
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Tests — confirm the skeleton's invariants before agents ever touch it.
// ──────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny GC-tracked type for the smoke test.
    struct Cell0 {
        next: Cell<Option<Gc<Cell0>>>,
        marker_calls: Cell<usize>,
    }

    impl Trace for Cell0 {
        fn trace(&self, m: &mut Marker) {
            self.marker_calls.set(self.marker_calls.get() + 1);
            if let Some(n) = self.next.get() {
                m.mark(n);
            }
        }
    }

    /// Roots for tests: just a single Gc<Cell0>, or none.
    struct OneRoot(Option<Gc<Cell0>>);
    impl Trace for OneRoot {
        fn trace(&self, m: &mut Marker) {
            if let Some(g) = self.0 {
                m.mark(g);
            }
        }
    }

    struct TwoRoots {
        first: Option<Gc<Cell0>>,
        second: Option<Gc<Cell0>>,
    }

    impl Trace for TwoRoots {
        fn trace(&self, m: &mut Marker) {
            if let Some(g) = self.first {
                m.mark(g);
            }
            if let Some(g) = self.second {
                m.mark(g);
            }
        }
    }

    #[derive(Clone)]
    struct FinalizerCell {
        id: usize,
        age: GcAge,
        finalized: std::rc::Rc<Cell<bool>>,
    }

    impl FinalizerCell {
        fn new(id: usize) -> Self {
            Self {
                id,
                age: GcAge::New,
                finalized: std::rc::Rc::new(Cell::new(false)),
            }
        }
    }

    impl FinalizerEntry for FinalizerCell {
        fn identity(&self) -> usize {
            self.id
        }

        fn age(&self) -> GcAge {
            self.age
        }

        fn is_finalized(&self) -> bool {
            self.finalized.get()
        }

        fn set_finalized(&self, finalized: bool) {
            self.finalized.set(finalized);
        }
    }

    fn finalizer_ids(objects: &[FinalizerCell]) -> Vec<usize> {
        objects.iter().map(|object| object.id).collect()
    }

    #[derive(Clone)]
    struct WeakCell {
        id: usize,
        live: bool,
        kind: WeakListKind,
    }

    impl WeakEntry for WeakCell {
        type Strong = usize;

        fn identity(&self) -> usize {
            self.id
        }

        fn list_kind(&self) -> WeakListKind {
            self.kind
        }

        fn upgrade(&self) -> Option<Self::Strong> {
            self.live.then_some(self.id)
        }
    }

    #[test]
    fn weak_registry_dedups_snapshots_and_retains_live_ids() {
        let mut registry = WeakRegistry::default();
        registry.push_unique(WeakCell {
            id: 1,
            live: true,
            kind: WeakListKind::WeakValues,
        });
        registry.push_unique(WeakCell {
            id: 1,
            live: true,
            kind: WeakListKind::Ephemeron,
        });
        registry.push_unique(WeakCell {
            id: 2,
            live: false,
            kind: WeakListKind::AllWeak,
        });
        registry.push_unique(WeakCell {
            id: 3,
            live: true,
            kind: WeakListKind::WeakValues,
        });

        let stats = registry.stats();
        assert_eq!(stats.weak_values, 1);
        assert_eq!(stats.ephemeron, 1);
        assert_eq!(stats.all_weak, 1);

        let snapshot = registry.live_snapshot();
        assert_eq!(snapshot, vec![3, 1]);
        assert_eq!(
            registry.stats(),
            WeakRegistryStats {
                tracked: 3,
                snapshot_live: 2,
                snapshot_dead: 1,
                retained: 2,
                weak_values: 1,
                ephemeron: 1,
                all_weak: 0,
            }
        );

        let keep: std::collections::HashSet<usize> = [3usize].into_iter().collect();
        registry.retain_identities(&keep);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.stats().retained, 1);
        assert_eq!(registry.stats().weak_values, 1);
        registry.remove_identity(3);
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn finalizer_registry_tracks_generational_cohorts() {
        let mut registry = FinalizerRegistry::default();
        registry.push_pending_unique(FinalizerCell::new(1));
        registry.push_pending_unique(FinalizerCell::new(2));

        let stats = registry.stats();
        assert_eq!(stats.finobj_new, 2);
        assert_eq!(stats.finobj_survival, 0);
        assert_eq!(stats.finobj_old1, 0);
        assert_eq!(stats.finobj_reallyold, 0);
        assert_eq!(stats.finobj_minor_scan, 2);

        registry.finish_minor_collection();
        let stats = registry.stats();
        assert_eq!(stats.finobj_new, 0);
        assert_eq!(stats.finobj_survival, 2);
        assert_eq!(stats.finobj_old1, 0);
        assert_eq!(stats.finobj_reallyold, 0);
        assert_eq!(stats.finobj_minor_scan, 2);

        registry.push_pending_unique(FinalizerCell::new(3));
        registry.finish_minor_collection();
        let stats = registry.stats();
        assert_eq!(stats.finobj_new, 0);
        assert_eq!(stats.finobj_survival, 1);
        assert_eq!(stats.finobj_old1, 2);
        assert_eq!(stats.finobj_reallyold, 0);
        assert_eq!(stats.finobj_minor_scan, 1);

        registry.finish_minor_collection();
        let stats = registry.stats();
        assert_eq!(stats.finobj_new, 0);
        assert_eq!(stats.finobj_survival, 0);
        assert_eq!(stats.finobj_old1, 1);
        assert_eq!(stats.finobj_reallyold, 2);
        assert_eq!(stats.finobj_minor_scan, 0);
    }

    #[test]
    fn finalizer_registry_minor_snapshot_uses_cohort_boundaries() {
        let mut registry = FinalizerRegistry::default();
        registry.push_pending_unique(FinalizerCell::new(1));
        registry.push_pending_unique(FinalizerCell::new(2));
        registry.push_pending_unique(FinalizerCell::new(3));
        registry.finish_minor_collection();
        registry.finish_minor_collection();
        registry.push_pending_unique(FinalizerCell::new(4));
        registry.push_pending_unique(FinalizerCell::new(5));

        assert_eq!(
            finalizer_ids(&registry.pending_minor_snapshot()),
            vec![4, 5],
            "minor finalizer scan must skip the old1/reallyold prefix"
        );

        registry.push_to_be_finalized(FinalizerCell::new(99));
        registry.promote_pending_to_finalized(vec![
            FinalizerCell::new(1),
            FinalizerCell::new(2),
            FinalizerCell::new(4),
        ]);

        let stats = registry.stats();
        assert_eq!(stats.finobj_old1, 1);
        assert_eq!(stats.finobj_new, 1);
        assert_eq!(stats.finobj_minor_scan, 1);
        assert_eq!(finalizer_ids(registry.pending()), vec![3, 5]);
        assert_eq!(
            finalizer_ids(registry.to_be_finalized()),
            vec![99, 4, 2, 1],
            "new to-be-finalized batches append behind older queued finalizers"
        );
    }

    #[test]
    fn finalizer_registry_marks_and_clears_finalized_bit() {
        let mut registry = FinalizerRegistry::default();
        let object = FinalizerCell::new(1);

        assert!(!object.is_finalized());
        registry.push_pending_unique(object.clone());
        assert!(object.is_finalized());

        registry.push_pending_unique(object.clone());
        assert_eq!(registry.pending_len(), 1);

        registry.promote_pending_to_finalized(vec![object.clone()]);
        assert!(object.is_finalized());
        assert_eq!(registry.pending_len(), 0);
        assert_eq!(registry.to_be_finalized_len(), 1);

        let popped = registry.pop_to_be_finalized().unwrap();
        assert_eq!(popped.id, 1);
        assert!(!object.is_finalized());

        registry.push_pending_unique(object.clone());
        assert!(object.is_finalized());
        assert_eq!(registry.pending_len(), 1);
    }

    #[test]
    fn alloc_and_drop_all() {
        let heap = Heap::new();
        heap.unpause();
        let _a = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let _b = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        assert!(heap.bytes_used() > 0);
        heap.drop_all();
        assert_eq!(heap.bytes_used(), 0);
    }

    fn list_len(heap: &Heap, mut cursor: Option<NonNull<GcBox<dyn Trace>>>) -> usize {
        let mut count = 0usize;
        while let Some(ptr) = cursor {
            count += 1;
            cursor = heap.header_from_ptr(ptr).next.get();
        }
        count
    }

    #[test]
    fn finalizer_intrusive_lists_sweep_and_drop() {
        let heap = Heap::new();
        heap.unpause();
        let _normal = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let finobj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let tobefnz = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        assert!(heap.move_allgc_to_finobj(finobj.as_trace_ptr()));
        assert!(heap.move_allgc_to_finobj(tobefnz.as_trace_ptr()));
        assert!(heap.move_finobj_to_tobefnz(tobefnz.as_trace_ptr()));
        assert_eq!(list_len(&heap, heap.head.get()), 1);
        assert_eq!(list_len(&heap, heap.finobj.get()), 1);
        assert_eq!(list_len(&heap, heap.tobefnz.get()), 1);
        assert_eq!(heap.allgc_count(), 3);

        heap.full_collect(&TwoRoots {
            first: Some(finobj),
            second: Some(tobefnz),
        });
        assert_eq!(list_len(&heap, heap.head.get()), 0);
        assert_eq!(list_len(&heap, heap.finobj.get()), 1);
        assert_eq!(list_len(&heap, heap.tobefnz.get()), 1);
        assert_eq!(heap.allgc_count(), 2);

        assert!(heap.move_tobefnz_to_allgc(tobefnz.as_trace_ptr()));
        heap.full_collect(&OneRoot(Some(tobefnz)));
        assert_eq!(list_len(&heap, heap.head.get()), 1);
        assert_eq!(list_len(&heap, heap.finobj.get()), 0);
        assert_eq!(list_len(&heap, heap.tobefnz.get()), 0);
        assert_eq!(heap.allgc_count(), 1);

        heap.drop_all();
        assert_eq!(heap.bytes_used(), 0);
    }

    #[test]
    fn account_buffer_refunded_on_sweep() {
        let heap = Heap::new();
        heap.unpause();
        let baseline = heap.bytes_used();
        {
            let a = heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            });
            assert!(heap.bytes_used() > baseline);
            a.account_buffer(&heap, 4096);
            assert_eq!(
                a.header().size(),
                std::mem::size_of::<GcBox<Cell0>>() + 4096
            );
        }
        // Drop the only root path (a is no longer Trace-visible). The +4096
        // must be refunded via header.size when the box is swept.
        heap.full_collect(&OneRoot(None));
        assert_eq!(
            heap.bytes_used(),
            baseline,
            "account_buffer charge must be fully refunded by sweep"
        );
    }

    #[test]
    fn account_buffer_noop_on_uncollected() {
        let heap = Heap::new();
        heap.unpause();
        let g = Gc::new_uncollected(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let before = heap.bytes_used();
        g.account_buffer(&heap, 8192);
        assert_eq!(
            heap.bytes_used(),
            before,
            "uncollected box must not charge the pacer"
        );
    }

    #[test]
    fn collect_unreachable_frees_bytes() {
        let heap = Heap::new();
        heap.unpause();
        let _a = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let bytes_before = heap.bytes_used();
        assert!(bytes_before > 0);
        // No roots — everything should sweep.
        heap.full_collect(&OneRoot(None));
        assert_eq!(heap.bytes_used(), 0);
        assert_eq!(heap.collections(), 1);
    }

    #[test]
    fn collect_keeps_reachable() {
        let heap = Heap::new();
        heap.unpause();
        let root = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let bytes_before = heap.bytes_used();
        heap.full_collect(&OneRoot(Some(root)));
        assert_eq!(heap.bytes_used(), bytes_before);
        assert_eq!(root.marker_calls.get(), 1);
    }

    #[test]
    fn allocations_start_new_and_white() {
        let heap = Heap::new();
        heap.unpause();
        let obj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        assert_eq!(obj.age(), GcAge::New);
        assert!(obj.color().is_white());
    }

    #[test]
    fn allocation_tokens_track_exact_live_box() {
        let heap = Heap::new();
        heap.unpause();
        let obj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let id = obj.identity();

        assert_eq!(
            heap.allocation_token(id),
            None,
            "lazy registration: a freshly allocated box has no token until it is downgraded"
        );

        let token = heap.register_allocation_token(id);
        assert_eq!(
            heap.register_allocation_token(id),
            token,
            "registration is get-or-insert: re-registering a live identity returns the same token"
        );
        assert_eq!(heap.allocation_token(id), Some(token));
        assert!(heap.contains_allocation(id, token));
        assert!(!heap.contains_allocation(id, token + 1));

        heap.full_collect(&OneRoot(None));
        assert_eq!(heap.allocation_token(id), None);
        assert!(!heap.contains_allocation(id, token));
    }

    #[test]
    fn registering_after_sweep_yields_a_distinct_token_on_address_reuse() {
        let heap = Heap::new();
        heap.unpause();
        let first = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let id = first.identity();
        let first_token = heap.register_allocation_token(id);

        heap.full_collect(&OneRoot(None));
        assert_eq!(
            heap.allocation_token(id),
            None,
            "sweep removes the token for the dead identity"
        );

        let second_token = heap.register_allocation_token(id);
        assert_ne!(
            first_token, second_token,
            "monotonic tokens keep address reuse from resurrecting a stale weak handle"
        );
        assert!(!heap.contains_allocation(id, first_token));
        assert!(heap.contains_allocation(id, second_token));
    }

    #[test]
    fn allocation_during_incremental_sweep_survives_current_cycle() {
        let heap = Heap::new();
        heap.unpause();
        let old_dead = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let old_id = old_dead.identity();
        heap.register_allocation_token(old_id);

        let outcome = heap.incremental_run_until_state_with_post_mark(
            &OneRoot(None),
            GcState::SweepAllGc,
            1024,
            |_| {},
        );
        assert_eq!(outcome, StepOutcome::InProgress);
        assert_eq!(heap.gc_state(), GcState::SweepAllGc);

        let new_during_sweep = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let new_id = new_during_sweep.identity();
        heap.register_allocation_token(new_id);

        loop {
            let outcome = heap.incremental_step_with_post_mark(
                &OneRoot(None),
                StepBudget::from_work(64),
                |_| {},
            );
            if matches!(outcome, StepOutcome::Paused) {
                break;
            }
        }

        assert_eq!(heap.allocation_token(old_id), None);
        assert!(heap.allocation_token(new_id).is_some());
        assert_eq!(heap.allgc_count(), 1);

        heap.full_collect(&OneRoot(None));
        assert_eq!(heap.allocation_token(new_id), None);
        assert_eq!(heap.allgc_count(), 0);
    }

    #[test]
    fn promote_and_reset_all_ages() {
        let heap = Heap::new();
        heap.unpause();
        let a = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let b = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        heap.promote_all_to_old();
        assert_eq!(a.age(), GcAge::Old);
        assert_eq!(b.age(), GcAge::Old);
        assert_eq!(a.color(), Color::Black);
        assert_eq!(b.color(), Color::Black);

        heap.reset_all_ages();
        assert_eq!(a.age(), GcAge::New);
        assert_eq!(b.age(), GcAge::New);
        assert!(a.color().is_white());
        assert!(b.color().is_white());
    }

    #[test]
    fn generational_barriers_update_ages() {
        let heap = Heap::new();
        heap.unpause();
        let parent = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let child = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);
        heap.generational_backward_barrier(parent);
        assert_eq!(parent.age(), GcAge::Touched1);
        assert_eq!(parent.color(), Color::Gray);

        heap.generational_forward_barrier(parent, child);
        assert_eq!(child.age(), GcAge::Old0);
    }

    #[test]
    fn minor_collect_frees_young_and_keeps_old() {
        let heap = Heap::new();
        heap.unpause();
        let old_unreachable = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        old_unreachable.set_age(GcAge::Old);
        old_unreachable.set_color(Color::Black);
        let _young_unreachable = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let young_survivor = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        heap.minor_collect_with_post_mark(&OneRoot(Some(young_survivor)), |_| {});

        assert_eq!(heap.allgc_count(), 2);
        assert_eq!(old_unreachable.age(), GcAge::Old);
        assert_eq!(young_survivor.age(), GcAge::Survival);
        assert!(young_survivor.color().is_white());
    }

    #[test]
    fn minor_collect_skips_untouched_old_root_scan_work() {
        let heap = Heap::new();
        heap.unpause();
        let old_root = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        old_root.set_age(GcAge::Old);
        old_root.set_color(Color::Black);
        let young_root = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        heap.minor_collect_with_post_mark(
            &TwoRoots {
                first: Some(old_root),
                second: Some(young_root),
            },
            |_| {},
        );

        let stats = heap.last_mark_stats();
        assert_eq!(stats.marked, 2);
        assert_eq!(stats.marked_old, 1);
        assert_eq!(stats.marked_young, 1);
        assert_eq!(stats.traced, 1);
        assert_eq!(stats.traced_old, 0);
        assert_eq!(stats.traced_young, 1);
        assert_eq!(old_root.marker_calls.get(), 0);
        assert_eq!(young_root.marker_calls.get(), 1);
        assert_eq!(old_root.age(), GcAge::Old);
        assert_eq!(young_root.age(), GcAge::Survival);
    }

    #[test]
    fn minor_collect_traces_touched_old_parent() {
        let heap = Heap::new();
        heap.unpause();
        let old_root = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        old_root.set_age(GcAge::Old);
        old_root.set_color(Color::Black);
        let young_child = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        old_root.next.set(Some(young_child));
        heap.generational_backward_barrier(old_root);

        heap.minor_collect_with_post_mark(&OneRoot(Some(old_root)), |_| {});

        let stats = heap.last_mark_stats();
        assert_eq!(stats.marked, 2);
        assert_eq!(stats.marked_old, 1);
        assert_eq!(stats.marked_young, 1);
        assert_eq!(stats.traced, 2);
        assert_eq!(stats.traced_old, 1);
        assert_eq!(stats.traced_young, 1);
        assert_eq!(old_root.marker_calls.get(), 1);
        assert_eq!(young_child.marker_calls.get(), 1);
        assert_eq!(old_root.age(), GcAge::Touched2);
        assert_eq!(young_child.age(), GcAge::Survival);
    }

    #[test]
    fn minor_sweep_uses_generation_cursors_to_skip_old_tail() {
        let heap = Heap::new();
        heap.unpause();
        let mut old_objects = Vec::new();
        for _ in 0..64 {
            old_objects.push(heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            }));
        }
        heap.promote_all_to_old();
        let young_root = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        heap.minor_collect_with_post_mark(&OneRoot(Some(young_root)), |_| {});

        let stats = heap.last_sweep_stats();
        assert_eq!(stats.visited, 1);
        assert_eq!(stats.visited_young, 1);
        assert_eq!(stats.visited_old, 0);
        assert_eq!(heap.allgc_count(), old_objects.len() + 1);
        assert_eq!(young_root.age(), GcAge::Survival);
    }

    #[test]
    fn full_sweep_corrects_generation_cursors_when_cursor_object_is_freed() {
        let heap = Heap::new();
        heap.unpause();
        let _old = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        heap.promote_all_to_old();
        assert!(heap.survival.get().is_some());
        assert!(heap.old1.get().is_some());
        assert!(heap.reallyold.get().is_some());

        heap.full_collect(&OneRoot(None));

        assert_eq!(heap.allgc_count(), 0);
        assert_eq!(heap.survival.get(), None);
        assert_eq!(heap.old1.get(), None);
        assert_eq!(heap.reallyold.get(), None);
        assert_eq!(heap.firstold1.get(), None);
        assert_eq!(heap.last_sweep_stats().freed, 1);
    }

    /// Issue #263 list-mechanics invariant (inverts the former W1
    /// `cross_list_move_deletes_grayagain_entry` pin): a cross-list move of a
    /// gray-listed object PRESERVES its grayagain entry and keeps
    /// `HDR_GRAY_LISTED` set. `unlink_from_list -> correct_generation_pointers`
    /// no longer touches gray-list membership — matching C, where the gray
    /// `gclist` link is orthogonal to the owner chain and neither
    /// `luaC_checkfinalizer` (allgc->finobj) nor `udata2finalize`
    /// (tobefnz->allgc) removes the object from `grayagain`. Covers both
    /// transitions, and every move still returns `true`. Deterministic.
    #[test]
    fn cross_list_move_preserves_grayagain_entry() {
        let heap = Heap::new();
        heap.unpause();
        let obj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        obj.set_age(GcAge::Old1);
        obj.set_color(Color::Gray);
        heap.remember_minor_revisit(obj.as_trace_ptr());
        assert_eq!(heap.grayagain_count(), 1);
        assert!(heap.header_from_ptr(obj.as_trace_ptr()).gray_listed());
        assert!(heap.move_allgc_to_finobj(obj.as_trace_ptr()));
        assert_eq!(
            heap.grayagain_count(),
            1,
            "── issue #263: allgc->finobj move preserves the grayagain entry"
        );
        assert!(heap.header_from_ptr(obj.as_trace_ptr()).gray_listed());

        let heap = Heap::new();
        heap.unpause();
        let obj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        assert!(heap.move_allgc_to_finobj(obj.as_trace_ptr()));
        assert!(heap.move_finobj_to_tobefnz(obj.as_trace_ptr()));
        obj.set_age(GcAge::Old1);
        obj.set_color(Color::Gray);
        heap.remember_minor_revisit(obj.as_trace_ptr());
        assert_eq!(heap.grayagain_count(), 1);
        assert!(heap.move_tobefnz_to_allgc(obj.as_trace_ptr()));
        assert_eq!(
            heap.grayagain_count(),
            1,
            "── issue #263: tobefnz->allgc move preserves the grayagain entry"
        );
        assert!(heap.header_from_ptr(obj.as_trace_ptr()).gray_listed());
    }

    /// Test matrix G3 (graph-shaped) — the acceptance test for issue #263.
    /// Root -> exact-`Old` parent (skipped by `Marker::should_trace_age` in a
    /// minor) -> a gray-listed `Old1` transitional object -> a `New` young
    /// child. The transitional is moved off `allgc` (the `setmetatable`-with-
    /// `__gc` path, `move_allgc_to_finobj`), then a minor runs.
    ///
    /// C-faithful contract: the move must PRESERVE the transitional's grayagain
    /// membership. In upstream Lua the gray link is a separate `gclist` field,
    /// so `luaC_checkfinalizer`'s allgc->finobj move (`lgc.c`) touches only the
    /// owner chain and the generational cursors (`correctpointers`) and leaves
    /// the object on `grayagain`; membership is reconciled only during
    /// collection (`correctgraylist`) or dropped when the box is freed. Because
    /// the parent is exact-`Old` (never descended in a minor), that surviving
    /// grayagain entry is the ONLY path by which the next minor re-marks the
    /// transitional and reaches its young child.
    ///
    /// Pre-fix (pristine origin/main) the move deleted the entry as a side
    /// effect of `unlink_from_list -> correct_generation_pointers`, so the minor
    /// had no path to the child and swept the reachable object
    /// (`allgc_count` 3 -> 2). With #263 fixed the grayagain entry survives the
    /// move and the child lives (`allgc_count` stays 3).
    #[test]
    fn g3_moved_transitional_keeps_young_child_reachable() {
        let heap = Heap::new();
        heap.unpause();
        let child = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let transitional = heap.allocate(Cell0 {
            next: Cell::new(Some(child)),
            marker_calls: Cell::new(0),
        });
        let parent = heap.allocate(Cell0 {
            next: Cell::new(Some(transitional)),
            marker_calls: Cell::new(0),
        });
        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);
        transitional.set_age(GcAge::Old1);
        transitional.set_color(Color::Gray);
        heap.remember_minor_revisit(transitional.as_trace_ptr());
        assert_eq!(heap.grayagain_count(), 1);
        assert_eq!(heap.allgc_count(), 3);

        assert!(heap.move_allgc_to_finobj(transitional.as_trace_ptr()));
        assert_eq!(
            heap.grayagain_count(),
            1,
            "── issue #263: cross-list move preserves the grayagain entry"
        );

        heap.minor_collect_with_post_mark(&OneRoot(Some(parent)), |_| {});

        assert_eq!(
            heap.allgc_count(),
            3,
            "reachable young child survives the minor because the moved \
             transitional kept its grayagain revisit entry"
        );
    }

    /// Issue #263, `move_tobefnz_to_allgc` variant of the G3 acceptance test.
    /// Same graph as `g3_moved_transitional_keeps_young_child_reachable`, but
    /// the transitional travels allgc -> finobj -> tobefnz, is remembered for
    /// revisit there, and is moved BACK to allgc (the `udata2finalize` return
    /// path). That move must PRESERVE its grayagain entry, so the following
    /// minor re-marks the transitional and its reachable young child survives.
    ///
    /// Pre-fix this move deleted the entry and the minor freed the child
    /// (`allgc_count` 3 -> 2); with #263 fixed the entry survives and the child
    /// lives (count stays 3). This keeps the tobefnz->allgc transition covered
    /// by a non-ignored liveness test alongside the allgc->finobj acceptance
    /// test above (the redundant allgc->finobj baseline pin was removed with
    /// the fix).
    /// Issue #263, codex-review variant: membership must survive the
    /// `finobj -> tobefnz` move itself, and `sweep_young` must reconcile the
    /// entry correctly while the object REMAINS on tobefnz across minors —
    /// the other two G3 tests move the object back to allgc before
    /// collecting, so neither proves this half. A `Touched1` transitional is
    /// remembered while on finobj, moved to tobefnz, and left there for two
    /// minors: the reachable young child ages New -> Survival -> Old1, the
    /// transitional ages Touched1 -> Touched2 -> Old (C's correctgraylist
    /// progression), and the grayagain entry persists exactly until the
    /// transitional reaches Old (count 1 -> 1 -> 0).
    #[test]
    fn g3_transitional_remaining_on_tobefnz_reconciles_across_minors() {
        let heap = Heap::new();
        heap.unpause();
        let child = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let transitional = heap.allocate(Cell0 {
            next: Cell::new(Some(child)),
            marker_calls: Cell::new(0),
        });
        let parent = heap.allocate(Cell0 {
            next: Cell::new(Some(transitional)),
            marker_calls: Cell::new(0),
        });
        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);
        transitional.set_age(GcAge::Touched1);
        transitional.set_color(Color::Black);

        assert!(heap.move_allgc_to_finobj(transitional.as_trace_ptr()));
        heap.remember_minor_revisit(transitional.as_trace_ptr());
        assert_eq!(heap.grayagain_count(), 1);

        assert!(heap.move_finobj_to_tobefnz(transitional.as_trace_ptr()));
        assert_eq!(
            heap.grayagain_count(),
            1,
            "── issue #263: finobj->tobefnz move preserves the grayagain entry"
        );
        assert!(heap
            .header_from_ptr(transitional.as_trace_ptr())
            .gray_listed());

        heap.minor_collect_with_post_mark(&OneRoot(Some(parent)), |_| {});
        assert_eq!(child.age(), GcAge::Survival, "child New -> Survival");
        assert_eq!(
            transitional.age(),
            GcAge::Touched2,
            "transitional Touched1 -> Touched2 while on tobefnz"
        );
        assert_eq!(heap.grayagain_count(), 1, "still tracked");
        assert_eq!(heap.allgc_count(), 3, "child reachable after minor 1");

        heap.minor_collect_with_post_mark(&OneRoot(Some(parent)), |_| {});
        assert_eq!(child.age(), GcAge::Old1, "child Survival -> Old1");
        assert_eq!(
            transitional.age(),
            GcAge::Old,
            "transitional Touched2 -> Old while on tobefnz"
        );
        assert_eq!(
            heap.grayagain_count(),
            1,
            "transitional retires at Old, but the child it kept young is now \
             itself an Old1 tracked survivor — the obligation follows the \
             live subgraph, not just the finalizable object"
        );
        assert_eq!(heap.allgc_count(), 3, "child reachable after minor 2");

        heap.minor_collect_with_post_mark(&OneRoot(Some(parent)), |_| {});
        assert_eq!(child.age(), GcAge::Old, "child Old1 -> Old");
        assert_eq!(
            heap.grayagain_count(),
            0,
            "once the whole subgraph reaches Old the revisit obligation is \
             fully retired (C correctgraylist)"
        );
        assert_eq!(heap.allgc_count(), 3, "child reachable throughout — the #263 guarantee");
    }

    #[test]
    fn g3_moved_transitional_via_tobefnz_keeps_young_child_reachable() {
        let heap = Heap::new();
        heap.unpause();
        let child = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let transitional = heap.allocate(Cell0 {
            next: Cell::new(Some(child)),
            marker_calls: Cell::new(0),
        });
        let parent = heap.allocate(Cell0 {
            next: Cell::new(Some(transitional)),
            marker_calls: Cell::new(0),
        });
        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);
        transitional.set_age(GcAge::Old1);
        transitional.set_color(Color::Gray);

        assert!(heap.move_allgc_to_finobj(transitional.as_trace_ptr()));
        assert!(heap.move_finobj_to_tobefnz(transitional.as_trace_ptr()));
        heap.remember_minor_revisit(transitional.as_trace_ptr());
        assert_eq!(heap.grayagain_count(), 1);

        assert!(heap.move_tobefnz_to_allgc(transitional.as_trace_ptr()));
        assert_eq!(
            heap.grayagain_count(),
            1,
            "── issue #263: tobefnz->allgc move preserves the grayagain entry"
        );

        heap.minor_collect_with_post_mark(&OneRoot(Some(parent)), |_| {});

        assert_eq!(
            heap.allgc_count(),
            3,
            "reachable young child survives the minor because the tobefnz->allgc \
             move kept the transitional's grayagain revisit entry"
        );
    }

    /// W1 teardown ordering (test matrix G3 teardown case / drop_all). A
    /// gray-listed object is present when `drop_all` runs;
    /// `clear_generation_cursors` -> `clear_grayagain` empties the grayagain
    /// `Vec` (and clears flags) *before* any `drop_list` frees a box, so no
    /// grayagain entry can point at a freed box. After teardown the set is
    /// empty and the heap holds nothing.
    #[test]
    fn drop_all_clears_grayagain_before_freeing() {
        let heap = Heap::new();
        heap.unpause();
        let obj = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        obj.set_age(GcAge::Old);
        heap.generational_backward_barrier(obj);
        assert_eq!(heap.grayagain_count(), 1);

        heap.drop_all();

        assert_eq!(heap.grayagain_count(), 0);
        assert_eq!(heap.allgc_count(), 0);
    }

    /// Header-size regression for #113 Wave 1. Removing the `gray_next`
    /// grayagain fat pointer shrinks `GcHeader` from **40 B to 24 B on
    /// 64-bit** (`color + age + flags + pad + size(u32) + next(16)`), align 8.
    /// The wasm32 figure is 24 -> 16 B (an 8-B fat pointer), pinned at
    /// compile time by the `const` size asserts beside the `GcHeader`
    /// definition; this runtime test is the 64-bit companion. Issue #267 left
    /// the header shape untouched (its owner-tag experiment was reverted after
    /// the codex review found it unsound), so the offset-3 byte stays padding.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn gcheader_is_24_bytes_after_grayagain_diet() {
        assert_eq!(std::mem::size_of::<GcHeader>(), 24);
        assert_eq!(std::mem::align_of::<GcHeader>(), 8);
        assert_eq!(
            std::mem::size_of::<GcBox<u64>>(),
            32,
            "a GcBox<u64> stays header(24) + value(8) with no growth"
        );
    }

    #[test]
    fn full_sweep_unlinks_freed_grayagain_entries() {
        let heap = Heap::new();
        heap.unpause();
        let parent = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        heap.promote_all_to_old();
        heap.generational_backward_barrier(parent);
        assert_eq!(heap.grayagain_count(), 1);

        heap.full_collect(&OneRoot(None));

        assert_eq!(heap.allgc_count(), 0);
        assert_eq!(heap.grayagain_count(), 0);

        let young = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        heap.minor_collect_with_post_mark(&OneRoot(Some(young)), |_| {});
        assert_eq!(young.age(), GcAge::Survival);
    }

    #[test]
    fn grayagain_links_object_once() {
        let heap = Heap::new();
        heap.unpause();
        let parent = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);

        heap.generational_backward_barrier(parent);
        heap.generational_backward_barrier(parent);

        assert_eq!(heap.grayagain_count(), 1);
    }

    #[test]
    fn grayagain_list_carries_old1_until_old() {
        let heap = Heap::new();
        heap.unpause();
        let survivor = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });

        heap.minor_collect_with_post_mark(&OneRoot(Some(survivor)), |_| {});
        assert_eq!(survivor.age(), GcAge::Survival);

        heap.minor_collect_with_post_mark(&OneRoot(Some(survivor)), |_| {});
        assert_eq!(survivor.age(), GcAge::Old1);

        heap.minor_collect_with_post_mark(&OneRoot(None), |_| {});
        assert_eq!(survivor.age(), GcAge::Old);
        assert_eq!(heap.allgc_count(), 1);
    }

    #[test]
    fn grayagain_list_carries_touched2_until_old() {
        let heap = Heap::new();
        heap.unpause();
        let parent = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        parent.set_age(GcAge::Old);
        parent.set_color(Color::Black);
        heap.generational_backward_barrier(parent);

        heap.minor_collect_with_post_mark(&OneRoot(None), |_| {});
        assert_eq!(parent.age(), GcAge::Touched2);

        heap.minor_collect_with_post_mark(&OneRoot(None), |_| {});
        assert_eq!(parent.age(), GcAge::Old);
        assert_eq!(parent.marker_calls.get(), 2);
    }

    #[test]
    fn collect_traverses_cycles() {
        let heap = Heap::new();
        heap.unpause();
        let a = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let b = heap.allocate(Cell0 {
            next: Cell::new(Some(a)),
            marker_calls: Cell::new(0),
        });
        a.next.set(Some(b)); // cycle
                             // With a as root, both should survive.
        heap.full_collect(&OneRoot(Some(a)));
        assert_eq!(a.marker_calls.get(), 1);
        assert_eq!(b.marker_calls.get(), 1);
        // Drop the only root path; cycle should now be collected.
        // (Note: `a` and `b` are still on the stack as Gc<Cell0> handles, but
        // they're not in a Trace-visible position.)
        heap.full_collect(&OneRoot(None));
        assert_eq!(heap.bytes_used(), 0);
    }

    #[test]
    fn heap_guard_stacks() {
        assert!(
            with_current_heap(|heap| heap.is_none()),
            "no guard initially"
        );
        let h1 = Heap::new();
        h1.unpause();
        {
            let _g1 = HeapGuard::push(&h1);
            assert!(with_current_heap(|heap| heap.is_some()));
            let h2 = Heap::new();
            h2.unpause();
            {
                let _g2 = HeapGuard::push(&h2);
                // top of stack is h2
                with_current_heap(|heap| {
                    assert!(std::rc::Rc::ptr_eq(heap.unwrap(), &h2));
                });
            }
            // _g2 dropped — top is back to h1
            with_current_heap(|heap| {
                assert!(std::rc::Rc::ptr_eq(heap.unwrap(), &h1));
            });
        }
        assert!(
            with_current_heap(|heap| heap.is_none()),
            "stack empty after all guards drop"
        );
    }

    #[test]
    fn step_threshold_triggers_collect() {
        let heap = Heap::new();
        heap.unpause();
        // Allocate enough boxes to exceed the default 64KB threshold.
        let mut keeps = Vec::new();
        for _ in 0..64 {
            // ~1KB per box (Cell0 is small, but allocating many headers
            // accumulates). For the threshold test we'd typically allocate
            // larger objects; this is a smoke test.
            keeps.push(heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            }));
        }
        // Build roots that retain all of keeps via individual marks.
        struct ManyRoots<'a>(&'a [Gc<Cell0>]);
        impl<'a> Trace for ManyRoots<'a> {
            fn trace(&self, m: &mut Marker) {
                for g in self.0.iter() {
                    m.mark(*g);
                }
            }
        }
        heap.step(&ManyRoots(&keeps));
        // step is a no-op below threshold; all roots retained.
        assert!(heap.bytes_used() > 0);
    }

    #[test]
    fn threshold_floored_after_collecting_tiny_heap() {
        let heap = Heap::new();
        heap.unpause();
        struct NoRoots;
        impl Trace for NoRoots {
            fn trace(&self, _m: &mut Marker) {}
        }
        for _ in 0..200 {
            heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            });
        }
        heap.full_collect(&NoRoots);
        assert!(
            heap.threshold_bytes() >= GC_MIN_THRESHOLD,
            "threshold {} collapsed below floor {}; a churning program would full-collect per allocation",
            heap.threshold_bytes(),
            GC_MIN_THRESHOLD
        );
    }

    fn build_chain(heap: &Heap, len: usize) -> Gc<Cell0> {
        let head = heap.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let mut cur = head;
        for _ in 1..len {
            let n = heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            });
            cur.next.set(Some(n));
            cur = n;
        }
        head
    }

    #[test]
    fn budget_zero_does_some_work() {
        let heap = Heap::new();
        heap.unpause();
        let head = build_chain(&heap, 8);
        let roots = OneRoot(Some(head));
        let budget = StepBudget::from_work(0);
        let outcome = heap.incremental_step_with_post_mark(&roots, budget, |_| {});
        assert_ne!(outcome, StepOutcome::SkippedStopped);
        assert_ne!(heap.gc_state(), GcState::Pause);
    }

    #[test]
    fn run_until_state_stops_before_next_phase_work() {
        let heap = Heap::new();
        heap.unpause();
        let head = build_chain(&heap, 8);
        let roots = OneRoot(Some(head));
        let atomic_calls = Cell::new(0);

        let outcome =
            heap.incremental_run_until_state_with_post_mark(&roots, GcState::Atomic, 1024, |_| {
                atomic_calls.set(atomic_calls.get() + 1)
            });
        assert_eq!(outcome, StepOutcome::InProgress);
        assert_eq!(heap.gc_state(), GcState::Atomic);
        assert_eq!(
            atomic_calls.get(),
            0,
            "atomic hook must not run before inspection"
        );

        let outcome = heap.incremental_run_until_state_with_post_mark(
            &roots,
            GcState::SweepAllGc,
            1024,
            |_| atomic_calls.set(atomic_calls.get() + 1),
        );
        assert_eq!(outcome, StepOutcome::InProgress);
        assert_eq!(heap.gc_state(), GcState::SweepAllGc);
        assert_eq!(
            atomic_calls.get(),
            1,
            "entering sweep must run the atomic hook once"
        );
    }

    #[test]
    fn larger_budget_drains_more_gray_than_smaller() {
        let small_heap = Heap::new();
        small_heap.unpause();
        let h1 = build_chain(&small_heap, 64);
        let r1 = OneRoot(Some(h1));
        let mut small_calls = 0;
        loop {
            small_calls += 1;
            let outcome =
                small_heap.incremental_step_with_post_mark(&r1, StepBudget::from_work(2), |_| {});
            if outcome == StepOutcome::Paused {
                break;
            }
            assert!(small_calls < 10_000, "did not converge");
        }

        let big_heap = Heap::new();
        big_heap.unpause();
        let h2 = build_chain(&big_heap, 64);
        let r2 = OneRoot(Some(h2));
        let mut big_calls = 0;
        loop {
            big_calls += 1;
            let outcome =
                big_heap.incremental_step_with_post_mark(&r2, StepBudget::from_work(64), |_| {});
            if outcome == StepOutcome::Paused {
                break;
            }
            assert!(big_calls < 10_000, "did not converge");
        }

        assert!(
            big_calls < small_calls,
            "expected big_calls={} < small_calls={}",
            big_calls,
            small_calls
        );
    }

    #[test]
    fn sweep_can_pause_and_resume() {
        let heap = Heap::new();
        heap.unpause();
        for _ in 0..16 {
            let _ = heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            });
        }
        let roots = OneRoot(None);
        let bytes_before = heap.bytes_used();
        assert!(bytes_before > 0);
        let mut step_count = 0;
        let mut saw_in_progress_during_sweep = false;
        loop {
            step_count += 1;
            let outcome =
                heap.incremental_step_with_post_mark(&roots, StepBudget::from_work(2), |_| {});
            if heap.gc_state().is_sweep() && outcome == StepOutcome::InProgress {
                saw_in_progress_during_sweep = true;
            }
            if outcome == StepOutcome::Paused {
                break;
            }
            assert!(step_count < 10_000, "did not converge");
        }
        assert!(saw_in_progress_during_sweep, "sweep never paused mid-list");
        assert_eq!(heap.bytes_used(), 0);
    }

    #[test]
    fn post_mark_runs_once_per_atomic() {
        let heap = Heap::new();
        heap.unpause();
        for _ in 0..32 {
            let _ = heap.allocate(Cell0 {
                next: Cell::new(None),
                marker_calls: Cell::new(0),
            });
        }
        let roots = OneRoot(None);
        let call_count = std::cell::Cell::new(0);
        let mut step_count = 0;
        loop {
            step_count += 1;
            let outcome =
                heap.incremental_step_with_post_mark(&roots, StepBudget::from_work(2), |_| {
                    call_count.set(call_count.get() + 1);
                });
            if outcome == StepOutcome::Paused {
                break;
            }
            assert!(step_count < 10_000, "did not converge");
        }
        assert_eq!(
            call_count.get(),
            1,
            "post_mark must run exactly once per cycle"
        );
    }

    #[test]
    fn full_collect_equivalent_to_incremental_to_pause() {
        let h1 = Heap::new();
        h1.unpause();
        let head1 = h1.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let _orphan1 = h1.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let _orphan2 = h1.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let roots1 = OneRoot(Some(head1));
        h1.full_collect(&roots1);
        let bytes_full = h1.bytes_used();

        let h2 = Heap::new();
        h2.unpause();
        let head2 = h2.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let _orphan3 = h2.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let _orphan4 = h2.allocate(Cell0 {
            next: Cell::new(None),
            marker_calls: Cell::new(0),
        });
        let roots2 = OneRoot(Some(head2));
        loop {
            let outcome =
                h2.incremental_step_with_post_mark(&roots2, StepBudget::from_work(1), |_| {});
            if outcome == StepOutcome::Paused {
                break;
            }
        }
        assert_eq!(h2.bytes_used(), bytes_full);
    }

    // ── issue #249: guard-less/bootstrap allocations must not outlive Heap::drop ──

    /// Sets an `Rc<Cell<bool>>` flag when the value it wraps drops, so a test
    /// can observe whether a box was actually freed.
    struct DropFlag(std::rc::Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    struct Tracked(#[allow(dead_code)] DropFlag);
    impl Trace for Tracked {
        fn trace(&self, _m: &mut Marker) {}
    }

    #[test]
    fn allocate_uncollected_survives_collection_but_is_freed_on_heap_drop() {
        let heap = Heap::new();
        heap.unpause();
        let dropped = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate_uncollected(Tracked(DropFlag(dropped.clone())));

        // Not on head/finobj/tobefnz, so a full collection with no roots at
        // all must not touch it.
        heap.full_collect(&OneRoot(None));
        assert!(
            !dropped.get(),
            "allocate_uncollected box must survive a full collection while the heap is alive"
        );

        drop(heap);
        assert!(
            dropped.get(),
            "allocate_uncollected box must be freed once its heap drops (issue #249)"
        );
    }

    #[test]
    fn bootstrapping_routes_allocate_to_the_uncollected_list() {
        let heap = Heap::new();
        heap.unpause();
        assert!(!heap.is_bootstrapping());

        heap.begin_bootstrap();
        let dropped = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(Tracked(DropFlag(dropped.clone())));

        // Routed through allocate_uncollected: invisible to the normal
        // collectable count and immune to a same-cycle collection.
        assert_eq!(
            heap.allgc_count(),
            0,
            "a bootstrap allocation must not join the normal collectable list"
        );
        heap.full_collect(&OneRoot(None));
        assert!(
            !dropped.get(),
            "a bootstrap allocation must survive collection while bootstrapping is active"
        );

        heap.end_bootstrap();
        drop(heap);
        assert!(
            dropped.get(),
            "a bootstrap allocation must still be freed when the heap drops"
        );
    }

    /// Pins the ownership-flag semantics the strict-guard checks key on
    /// (`GcRef::downgrade`/`account_buffer` panic for guard-less operations
    /// on any heap-owned box): a bootstrap box is heap-owned but not
    /// sweepable, so treating "not sweepable" as "not hazardous" would let
    /// a weak handle to it dangle after `drop_all` frees the box at heap
    /// teardown.
    #[test]
    fn ownership_flags_distinguish_all_three_allocation_paths() {
        let heap = Heap::new();
        let tracked = heap.allocate(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
        assert!(tracked.is_heap_owned());
        assert!(tracked.is_heap_tracked());

        let bootstrap =
            heap.allocate_uncollected(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
        assert!(
            bootstrap.is_heap_owned(),
            "bootstrap boxes die in drop_all — strict-guard hazard checks must see them"
        );
        assert!(!bootstrap.is_heap_tracked());

        let detached = Gc::new_uncollected(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
        assert!(!detached.is_heap_owned());
        assert!(!detached.is_heap_tracked());
    }

    #[test]
    fn end_bootstrap_restores_normal_sweepable_allocation() {
        let heap = Heap::new();
        heap.unpause();
        heap.begin_bootstrap();
        heap.end_bootstrap();

        let dropped = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(Tracked(DropFlag(dropped.clone())));
        assert_eq!(heap.allgc_count(), 1);

        heap.full_collect(&OneRoot(None));
        // Not a drop-flag assertion: under LUA_RS_GC_QUARANTINE=1, sweep
        // unlinks the box and parks it (poisoned) instead of freeing it
        // immediately, so its value's Drop doesn't run until heap teardown.
        // `allgc_count` reflects the unlink either way — quarantine mode
        // settles owner-list accounting the same as a real free.
        assert_eq!(
            heap.allgc_count(),
            0,
            "after end_bootstrap, an unreachable allocation must be swept normally"
        );
    }

    // ── issue #260: deterministic close — drain-until-stable drop_all + closed flag ──

    /// A `Trace` payload whose `Drop` flips its flag and then allocates a
    /// fresh drop-flag box into the currently-active heap. Exercises
    /// `drop_all`'s drain-until-stable loop: a destructor that allocates
    /// mid-teardown must have its box freed by a later pass, not stranded.
    struct AllocOnDrop {
        flag: std::rc::Rc<Cell<bool>>,
        inner: std::rc::Rc<Cell<bool>>,
    }
    impl Trace for AllocOnDrop {
        fn trace(&self, _m: &mut Marker) {}
    }
    impl Drop for AllocOnDrop {
        fn drop(&mut self) {
            self.flag.set(true);
            with_current_heap(|heap| {
                if let Some(heap) = heap {
                    let _ = heap.allocate(Tracked(DropFlag(self.inner.clone())));
                }
            });
        }
    }

    #[test]
    fn close_frees_objects_while_outer_guard_alive() {
        let heap = Heap::new();
        heap.unpause();
        let guard = HeapGuard::push(&heap);

        let dropped = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(Tracked(DropFlag(dropped.clone())));
        assert!(!dropped.get());

        heap.drop_all();
        assert!(
            dropped.get(),
            "drop_all must run the object's destructor during the close call, \
             while the outer guard is still alive"
        );
        assert!(heap.is_closed());
        assert_eq!(heap.bytes_used(), 0);
        drop(guard);
    }

    #[test]
    #[should_panic(expected = "closed heap")]
    fn allocate_into_closed_heap_panics() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);
        heap.drop_all();
        let _ = heap.allocate(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
    }

    #[test]
    fn destructor_allocating_during_teardown_does_not_leak() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);

        let outer = std::rc::Rc::new(Cell::new(false));
        let inner = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(AllocOnDrop {
            flag: outer.clone(),
            inner: inner.clone(),
        });

        heap.drop_all();
        assert!(outer.get(), "the destructor itself must have run");
        assert!(
            inner.get(),
            "the box the destructor allocated mid-teardown must be freed by a \
             later drain pass, not leaked"
        );
        assert_eq!(heap.bytes_used(), 0);
    }

    #[test]
    fn weak_handles_dead_immediately_after_close() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);

        let gc = heap.allocate(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
        let identity = gc.identity();
        let token = heap.register_allocation_token(identity);
        let weak = HeapRef::from_heap(&heap);
        assert!(
            weak.contains_allocation(identity, token),
            "weak handle upgrades while the box is live"
        );

        heap.drop_all();

        assert!(
            !weak.contains_allocation(identity, token),
            "weak handle must fail to upgrade the instant close clears the \
             allocation tokens, while the heap Rc is still alive"
        );
    }

    /// A `Trace` payload whose `Drop` allocates a fresh box and fires the
    /// generational-barrier path (`remember_minor_revisit`) on it, mid-drain.
    /// Codex finding 1 on #260: before the closed-heap gate, that pushed a
    /// pointer into grayagain which a later drain pass freed — a second
    /// `drop_all` (or `Heap::drop` after an explicit close) then dereferenced
    /// the freed header in `clear_grayagain`.
    struct BarrierOnDrop {
        flag: std::rc::Rc<Cell<bool>>,
        inner: std::rc::Rc<Cell<bool>>,
    }
    impl Trace for BarrierOnDrop {
        fn trace(&self, _m: &mut Marker) {}
    }
    impl Drop for BarrierOnDrop {
        fn drop(&mut self) {
            self.flag.set(true);
            with_current_heap(|heap| {
                if let Some(heap) = heap {
                    let fresh = heap.allocate(Tracked(DropFlag(self.inner.clone())));
                    heap.remember_minor_revisit(fresh.as_trace_ptr());
                }
            });
        }
    }

    #[test]
    fn teardown_barrier_cannot_repopulate_grayagain() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);

        let outer = std::rc::Rc::new(Cell::new(false));
        let inner = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(BarrierOnDrop {
            flag: outer.clone(),
            inner: inner.clone(),
        });

        heap.drop_all();
        assert!(outer.get(), "the destructor itself must have run");
        assert!(
            inner.get(),
            "the box the destructor allocated must still be drained"
        );
        assert_eq!(
            heap.grayagain_count(),
            0,
            "a barrier fired during teardown must not park a soon-freed \
             pointer in grayagain"
        );

        heap.drop_all();
        assert_eq!(heap.grayagain_count(), 0);
        assert_eq!(heap.bytes_used(), 0);
    }

    /// A `Trace` payload whose `Drop` allocates a fresh box, roots it, and
    /// invokes minor + full collections mid-drain. Codex round 2 finding 1 on
    /// #260: with only the barrier path gated, a destructor-run
    /// `minor_collect` reaches `sweep_young` → `replace_grayagain` and
    /// re-installs grayagain entries a later drain pass frees — recreating
    /// the second-`drop_all` UAF. Every collection entry point must be inert
    /// on a closed heap.
    struct CollectOnDrop {
        flag: std::rc::Rc<Cell<bool>>,
        inner: std::rc::Rc<Cell<bool>>,
    }
    struct TrackedRoot(Option<Gc<Tracked>>);
    impl Trace for TrackedRoot {
        fn trace(&self, m: &mut Marker) {
            if let Some(g) = self.0 {
                m.mark(g);
            }
        }
    }
    impl Trace for CollectOnDrop {
        fn trace(&self, _m: &mut Marker) {}
    }
    impl Drop for CollectOnDrop {
        fn drop(&mut self) {
            self.flag.set(true);
            with_current_heap(|heap| {
                if let Some(heap) = heap {
                    let fresh = heap.allocate(Tracked(DropFlag(self.inner.clone())));
                    let root = TrackedRoot(Some(fresh));
                    heap.minor_collect_with_post_mark(&root, |_: &mut Marker| {});
                    heap.full_collect(&root);
                    heap.step(&root);
                }
            });
        }
    }

    #[test]
    fn collections_invoked_by_teardown_destructor_are_inert() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);

        let outer = std::rc::Rc::new(Cell::new(false));
        let inner = std::rc::Rc::new(Cell::new(false));
        let _gc = heap.allocate(CollectOnDrop {
            flag: outer.clone(),
            inner: inner.clone(),
        });

        heap.drop_all();
        assert!(outer.get(), "the destructor itself must have run");
        assert!(
            inner.get(),
            "the box the destructor allocated must still be drained"
        );
        assert_eq!(
            heap.minor_collections(),
            0,
            "a minor collection invoked from a teardown destructor must be inert"
        );
        assert_eq!(
            heap.full_collections(),
            0,
            "a full collection invoked from a teardown destructor must be inert"
        );
        assert_eq!(heap.grayagain_count(), 0);

        heap.drop_all();
        assert_eq!(heap.grayagain_count(), 0);
        assert_eq!(heap.bytes_used(), 0);
        assert!(!heap.would_collect());
    }

    /// Codex finding 2 on #260, heap-level half: after close, the token
    /// machinery must refuse to mint (0 is never a valid token) and
    /// `contains_allocation` must be unconditionally false, so a post-close
    /// downgrade cannot resurrect a freed box as an upgradable weak target.
    #[test]
    fn post_close_token_minting_is_refused() {
        let heap = Heap::new();
        heap.unpause();
        let _guard = HeapGuard::push(&heap);

        let gc = heap.allocate(Tracked(DropFlag(std::rc::Rc::new(Cell::new(false)))));
        let identity = gc.identity();

        heap.drop_all();

        let token = heap.register_allocation_token(identity);
        assert_eq!(token, 0, "a closed heap must refuse to mint a token");
        assert!(
            !heap.contains_allocation(identity, token),
            "the refused token must never validate"
        );
        assert!(
            heap.allocation_token(identity).is_none(),
            "the refusal must not have touched the token map"
        );
    }
}
