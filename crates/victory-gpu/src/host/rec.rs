//! A host list's D3D12 list, with barrier calls joined.
//!
//! The state changes the host asks for (`crate::list::ensure_state`, the
//! aliasing before a texture's first upload, a twin's settling) and the
//! title's own barriers wait here instead of going to the list at once;
//! they go, in the order they were asked for, in one call, at the next use
//! of the list for anything else. Every use goes through [`Rec`]'s `Deref`
//! (and [`Rec::precise`]), so nothing is recorded before a barrier asked
//! for earlier: draws, dispatches, copies, clears, resolves, indirect
//! executions, queries, target changes and the list's closing all find
//! what is held already recorded. Only a reference to the list taken
//! before a barrier is asked for and used after it could pass the held
//! barriers; none is (a list cast or borrowed out of the `Rec` is used at
//! once).
//!
//! A barrier on a resource already held sends what is held first, so that
//! no call holds two changes of one resource (as the barriers came, one
//! call each, before). In a replay of capture replay5 joining the calls
//! that had no work between them saved 2.4 ms of 79.5 (2,490 calls joined,
//! 1,619 of them a texture's state change after its upload followed by the
//! next texture's aliasing).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

/// Barriers held, in the order asked for, and the calls they came in.
#[derive(Default)]
struct Join {
    barriers: Vec<D3D12_RESOURCE_BARRIER>,
}

impl Join {
    /// Holds `asked` after what is held. What is held goes to `send` first
    /// if `asked` names one of its resources.
    fn ask(
        &mut self,
        asked: &[D3D12_RESOURCE_BARRIER],
        send: impl FnOnce(&[D3D12_RESOURCE_BARRIER]),
    ) {
        let clash = asked
            .iter()
            .flat_map(named)
            .any(|r| self.barriers.iter().flat_map(named).any(|h| h == r));
        if clash {
            self.flush(send);
        }
        // SAFETY: a plain copy of the descriptions; nothing is released
        // through them (their pointers are borrowed, `ManuallyDrop`).
        self.barriers
            .extend(asked.iter().map(|b| unsafe { std::ptr::read(b) }));
    }

    /// What is held goes to `send`, in one call, if anything is.
    fn flush(&mut self, send: impl FnOnce(&[D3D12_RESOURCE_BARRIER])) -> bool {
        if self.barriers.is_empty() {
            return false;
        }
        send(&self.barriers);
        self.barriers.clear();
        true
    }
}

/// The resources a barrier names (interface pointers): a state change's,
/// an aliasing's two, an unordered access barrier's (none for the barrier
/// on every resource).
fn named(b: &D3D12_RESOURCE_BARRIER) -> impl Iterator<Item = usize> {
    // SAFETY: the union's member is the one `Type` says; pointer reads.
    let [first, second] = unsafe {
        match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                [raw(&b.Anonymous.Transition.pResource), None]
            }
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => [
                raw(&b.Anonymous.Aliasing.pResourceBefore),
                raw(&b.Anonymous.Aliasing.pResourceAfter),
            ],
            D3D12_RESOURCE_BARRIER_TYPE_UAV => [raw(&b.Anonymous.UAV.pResource), None],
            _ => [None, None],
        }
    };
    first.into_iter().chain(second)
}

fn raw(r: &Option<ID3D12Resource>) -> Option<usize> {
    r.as_ref()
        .map(|r| windows::core::Interface::as_raw(r) as usize)
}

/// Barriers held, and a reference to each resource they name: a resource
/// whose last other reference goes before the barriers are sent (a twin
/// replaced, say) lives until they are.
#[derive(Default)]
struct Held {
    join: Join,
    keep: Vec<ID3D12Resource>,
}

// SAFETY: interface pointers of free-threaded objects.
unsafe impl Send for Held {}

/// Since the last frame-rate line: barrier calls asked for, barriers in
/// them, and `ResourceBarrier` calls made of them.
pub(crate) static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) struct Rec {
    list: ID3D12GraphicsCommandList,
    precise: std::sync::OnceLock<Option<ID3D12GraphicsCommandList7>>,
    any: AtomicBool,
    held: Mutex<Held>,
}

impl Rec {
    pub(crate) fn new(list: ID3D12GraphicsCommandList) -> Self {
        Self {
            list,
            precise: std::sync::OnceLock::new(),
            any: AtomicBool::new(false),
            held: Mutex::new(Held::default()),
        }
    }

    /// The list's enhanced-barrier interface, with what is held recorded
    /// first.
    pub(crate) fn precise(&self) -> Option<&ID3D12GraphicsCommandList7> {
        use windows::core::Interface;
        let list = self
            .precise
            .get_or_init(|| {
                if crate::waits::precise() {
                    self.list.cast().ok()
                } else {
                    None
                }
            })
            .as_ref()?;
        self.flush();
        Some(list)
    }

    /// Holds `barriers` for the next use of the list.
    ///
    /// # Safety
    /// As `ResourceBarrier`'s: an open list, live resources.
    pub(crate) unsafe fn barriers(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        if barriers.is_empty() {
            return;
        }
        STATS[0].fetch_add(1, Relaxed);
        STATS[1].fetch_add(barriers.len() as u64, Relaxed);
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let Held { join, keep } = &mut *held;
        join.ask(barriers, |all| {
            // SAFETY: the barriers were asked for on this open list, in
            // order; their resources are alive (`keep`).
            unsafe { self.list.ResourceBarrier(all) };
            STATS[2].fetch_add(1, Relaxed);
            keep.clear();
        });
        for b in barriers {
            // SAFETY: as in `named`.
            unsafe {
                match b.Type {
                    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                        keep.extend((*b.Anonymous.Transition.pResource).clone());
                    }
                    D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {
                        keep.extend((*b.Anonymous.Aliasing.pResourceBefore).clone());
                        keep.extend((*b.Anonymous.Aliasing.pResourceAfter).clone());
                    }
                    D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                        keep.extend((*b.Anonymous.UAV.pResource).clone());
                    }
                    _ => {}
                }
            }
        }
        self.any.store(true, Relaxed);
    }

    /// What is held goes to the list, in one call. For a caller that hands
    /// the bare list to code that does not go through the `Rec`.
    pub(crate) fn flush(&self) {
        if !self.any.load(Relaxed) {
            return;
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        self.any.store(false, Relaxed);
        let Held { join, keep } = &mut *held;
        join.flush(|all| {
            // SAFETY: the barriers were asked for on this open list, in
            // order; their resources are alive (`keep`).
            unsafe { self.list.ResourceBarrier(all) };
            STATS[2].fetch_add(1, Relaxed);
        });
        keep.clear();
    }
}

impl std::ops::Deref for Rec {
    type Target = ID3D12GraphicsCommandList;

    /// The list, with what is held recorded first.
    fn deref(&self) -> &ID3D12GraphicsCommandList {
        self.flush();
        &self.list
    }
}

/// For the frame-rate line: barriers asked for on the host lists, the
/// calls they were asked in and the `ResourceBarrier` calls they went in
/// (fewer: joined).
pub(crate) fn line(frames: f64) {
    let [calls, barriers, made] = [0, 1, 2].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    if calls > 0.0 {
        tracing::info!(
            "barriers per frame: {barriers:.0} asked for in {calls:.0} calls, sent in {made:.0} ResourceBarrier calls"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;

    /// A resource pointer never called through (the barriers' pointers are
    /// borrowed, `ManuallyDrop`).
    fn fake(n: usize) -> ManuallyDrop<Option<ID3D12Resource>> {
        // SAFETY: a non-null pointer that is only compared, never used.
        ManuallyDrop::new(Some(unsafe {
            <ID3D12Resource as windows::core::Interface>::from_raw((n * 16) as *mut _)
        }))
    }

    fn change(n: usize) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: fake(n),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COMMON,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                }),
            },
        }
    }

    fn unordered(n: Option<usize>) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: n.map_or(ManuallyDrop::new(None), fake),
                }),
            },
        }
    }

    fn aliasing(before: usize, after: usize) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: fake(before),
                    pResourceAfter: fake(after),
                }),
            },
        }
    }

    /// The resources of each call sent (0 for the barrier on every
    /// resource), as `Join` was asked `asks` and flushed at the end.
    fn sent(asks: &[Vec<D3D12_RESOURCE_BARRIER>]) -> Vec<Vec<usize>> {
        let mut join = Join::default();
        let mut calls = Vec::new();
        let names = |all: &[D3D12_RESOURCE_BARRIER]| {
            all.iter()
                .map(|b| named(b).last().map_or(0, |r| r / 16))
                .collect::<Vec<_>>()
        };
        for ask in asks {
            join.ask(ask, |all| calls.push(names(all)));
        }
        join.flush(|all| calls.push(names(all)));
        calls
    }

    #[test]
    fn barriers_asked_one_at_a_time_go_in_one_call_in_order() {
        let calls = sent(&[
            vec![change(1)],
            vec![change(2)],
            vec![unordered(None)],
            vec![change(3)],
        ]);
        assert_eq!(calls, vec![vec![1, 2, 0, 3]]);
    }

    #[test]
    fn a_barrier_on_a_held_resource_sends_what_is_held_first() {
        let calls = sent(&[
            vec![change(1)],
            vec![change(2)],
            vec![change(1)],
            vec![change(3)],
        ]);
        assert_eq!(calls, vec![vec![1, 2], vec![1, 3]]);
    }

    #[test]
    fn unordered_access_and_aliasing_name_their_resources() {
        let calls = sent(&[
            vec![change(4)],
            vec![unordered(Some(4))],
            vec![aliasing(5, 6)],
            vec![change(6)],
        ]);
        assert_eq!(calls, vec![vec![4], vec![4, 6], vec![6]]);
        // The barrier on every resource names none: it joins anything.
        let calls = sent(&[
            vec![unordered(None)],
            vec![unordered(None)],
            vec![change(1)],
        ]);
        assert_eq!(calls, vec![vec![0, 0, 1]]);
    }

    #[test]
    fn a_call_asked_for_is_never_split() {
        // Its own repeats stay in it, as they were sent before.
        let calls = sent(&[vec![change(1)], vec![change(2), change(2), change(1)]]);
        assert_eq!(calls, vec![vec![1], vec![2, 2, 1]]);
    }

    #[test]
    fn nothing_held_sends_nothing() {
        let mut join = Join::default();
        assert!(!join.flush(|_| panic!("an empty call")));
        join.ask(&[change(1)], |_| panic!("nothing was held"));
        assert!(join.flush(|all| assert_eq!(all.len(), 1)));
        assert!(!join.flush(|_| panic!("sent twice")));
    }
}
