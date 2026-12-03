//! Synthetic BVH nodes used to qualify hardware traversal. The producer
//! writes them through a UAV and the consumer reads them after a UAV barrier.

use super::bitcode::{Attr, Bin, Cast, Term, V};
use super::shader::{OP_BVH64_INTERSECT_RAY, OP_CARD_LOAD, Shader, flags};
use crate::bvh;

/// Reconstruct the card's canonical VA from 256-byte units, add a node
/// offset in 64-byte units, and encode the BVH64 pointer.
pub(super) fn card_pointer(s: &mut Shader, c: usize, base: [V; 2], offset: V, kind: V) -> V {
    let i64t = s.m.int(64);
    let [k3, k6] = [3, 6].map(|n| s.m.int_const(i64t, n));
    let base_va = card_base(s, c, base);
    let offset = s.m.bin(c, Bin::Shl, offset, k6);
    let node_va = s.m.bin(c, Bin::Add, base_va, offset);
    let node = s.m.bin(c, Bin::LShr, node_va, k3);
    let address_bits = s.m.int_const(i64t, ((1i64 << 42) - 1) << 3);
    let address = s.m.bin(c, Bin::And, node, address_bits);
    let kind = s.m.cast(c, Cast::ZExt, kind, i64t);
    s.m.bin(c, Bin::Or, address, kind)
}

/// The card's canonical 64-bit address of a place given in 256-byte units
/// (32 bits, then 8): sign-extended from bit 47.
pub(super) fn card_base(s: &mut Shader, c: usize, base: [V; 2]) -> V {
    let i64t = s.m.int(64);
    let [k8, k16, k40] = [8, 16, 40].map(|n| s.m.int_const(i64t, n));
    let lo = s.m.cast(c, Cast::ZExt, base[0], i64t);
    let hi = s.m.cast(c, Cast::ZExt, base[1], i64t);
    let lo = s.m.bin(c, Bin::Shl, lo, k8);
    let hi = s.m.bin(c, Bin::Shl, hi, k40);
    let base48 = s.m.bin(c, Bin::Or, lo, hi);
    let base_shl = s.m.bin(c, Bin::Shl, base48, k16);
    s.m.bin(c, Bin::AShr, base_shl, k16)
}

/// [`OP_CARD_LOAD`]: `n` (1-4) dwords at the card's address `va` (64 bits),
/// as four (those past `n` undefined).
pub(super) fn card_load(s: &mut Shader, c: usize, va: V, n: u8) -> [V; 4] {
    let (i32t, i64t) = (s.t.i32, s.m.int(64));
    let k32 = s.m.int_const(i64t, 32);
    let lo = s.m.cast(c, Cast::Trunc, va, i32t);
    let hi = s.m.bin(c, Bin::LShr, va, k32);
    let hi = s.m.cast(c, Cast::Trunc, hi, i32t);
    let count = s.m.i32(u32::from(n));
    s.flags |= flags::INT64;
    let r = s.op(
        c,
        "cardLoad",
        Attr::ReadOnly,
        s.t.cbuf_ret,
        OP_CARD_LOAD,
        &[lo, hi, count],
    );
    std::array::from_fn(|k| s.m.extract(c, r, k as u32))
}

pub(super) fn card_result(s: &mut Shader, c: usize, missing_triangle: V, found: V) -> [V; 4] {
    let zero = s.m.i32(0);
    let miss = [s.m.i32(f32::INFINITY.to_bits()), zero, zero, zero];
    std::array::from_fn(|k| {
        let value = s.m.extract(c, found, k as u32);
        s.m.select(c, missing_triangle, miss[k], value)
    })
}

pub const NODE_PROBE_BYTES: u32 = 512;
pub const NODE_PROBE_ADDRESS: u32 = 256;
pub const NODE_PROBE_RESULT: u32 = 272;
pub const NODE_PROBE_CASES: usize = 6;

const CHILDREN: [u32; 4] = [0x105, 0x20c, 0x304, 0x400];
const CENTRES: [[f32; 3]; 4] = [
    [30.0, 0.0, 0.0],
    [10.0, 0.0, 0.0],
    [10.0, 5.0, 0.0],
    [20.0, 0.0, 0.0],
];
const DIRECTION: [f32; 3] = [1.0, 0.01, -0.005];
const EXTENT: f32 = 1000.0;
const TRIANGLE: [[f32; 3]; 3] = [[10.0, -1.0, -1.0], [10.0, 2.0, -1.0], [10.0, -1.0, 2.0]];
pub const NODE_PROBE_FOUND: [u32; 4] = [CHILDREN[1], CHILDREN[3], CHILDREN[0], bvh::NONE];

fn node_probe_data() -> [u32; 64] {
    let mut words = [0u32; 64];
    words[..4].copy_from_slice(&CHILDREN);
    for (n, centre) in CENTRES.iter().enumerate() {
        for a in 0..3 {
            words[4 + 6 * n + a] = (centre[a] - 1.0).to_bits();
            words[7 + 6 * n + a] = (centre[a] + 1.0).to_bits();
        }
    }
    words[32..36].copy_from_slice(&CHILDREN);
    // The same min/max bounds, packed as the low and high halves.
    let half_bounds: [[u32; 6]; 4] = [
        [0x4f40, 0xbc00, 0xbc00, 0x4fc0, 0x3c00, 0x3c00],
        [0x4880, 0xbc00, 0xbc00, 0x4980, 0x3c00, 0x3c00],
        [0x4880, 0x4400, 0xbc00, 0x4980, 0x4600, 0x3c00],
        [0x4cc0, 0xbc00, 0xbc00, 0x4d40, 0x3c00, 0x3c00],
    ];
    for (dst, bounds) in words[36..48].chunks_exact_mut(3).zip(half_bounds) {
        for (pair, word) in bounds.chunks_exact(2).zip(dst) {
            *word = pair[0] | pair[1] << 16;
        }
    }
    for (word, value) in words[48..].iter_mut().zip(TRIANGLE.into_iter().flatten()) {
        *word = value.to_bits();
    }
    words[63] = 4; // barycentric I of vertex 0 and J of vertex 1
    words
}

pub fn node_probe_writer() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let b = s.entry;
    let buffer = s.root_uav_handle(0);
    let undef = s.m.undef(s.t.i32);
    let (align, mask) = (s.m.i32(4), s.m.i8(15));
    for (n, words) in node_probe_data().chunks_exact(4).enumerate() {
        let mut args = vec![buffer, s.m.i32(n as u32 * 16), undef];
        args.extend(words.iter().map(|&word| s.m.i32(word)));
        args.extend([mask, align]);
        s.op(
            b,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            s.t.void,
            140,
            &args,
        );
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}

/// Interleaved box32, box16 and triangle tests from the same buffer, a
/// geometrical triangle miss, a missing triangle and a missing box.
pub fn node_probe() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let b = s.entry;
    let buffer = s.root_uav_handle(0);
    let (i32t, res, found) = (s.t.i32, s.t.res_ret, s.t.cbuf_ret);
    let (undef, align) = (s.m.undef(i32t), s.m.i32(4));
    let (at, two) = (s.m.i32(NODE_PROBE_ADDRESS), s.m.i8(3));
    let address = s.op(
        b,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        res,
        139,
        &[buffer, at, undef, two, align],
    );
    let address: [_; 2] = std::array::from_fn(|k| {
        let f = s.m.extract(b, address, k as u32);
        s.m.cast(b, Cast::Bitcast, f, i32t)
    });
    let sort = s.m.i32(bvh::BOX_SORT);
    let word1 = s.m.bin(b, Bin::Or, address[1], sort);
    let extent = s.m.f32(EXTENT.to_bits());
    let control =
        s.m.i32(bvh::DESCRIPTOR_TYPE << 28 | bvh::RETURN_BARYCENTRICS);
    let block = s.m.i32(3);
    let high_zero = s.m.i32(0);
    let all_nodes = s.m.i32(u32::MAX);
    let full =
        s.m.i32(bvh::SIZE_HIGH | bvh::DESCRIPTOR_TYPE << 28 | bvh::RETURN_BARYCENTRICS);
    let i64t = s.m.int(64);
    let k32 = s.m.int_const(i64t, 32);
    s.flags |= flags::INT64;
    let inverse = DIRECTION.map(|d| 1.0 / d);
    let tests = [
        (5, [0.0; 3], false),         // offset 0, box32
        (2 * 8 + 4, [0.0; 3], false), // offset 128, box16
        (3 * 8, [0.0; 3], false),     // offset 192, triangle
        (3 * 8, [0.0, 8.0, 0.0], false),
        (7, [0.0; 3], true),  // missing triangle: normalise to software miss
        (7, [0.0; 3], false), // missing box: retain child indices
    ];
    for (case, (pointer, origin, missing_triangle)) in tests.into_iter().enumerate() {
        // Keep the relative box32 check. The remaining cases exercise the
        // same full address reconstruction and descriptor as translated games.
        let mut args = if case == 0 {
            vec![
                address[0],
                word1,
                block,
                control,
                s.m.i32(pointer),
                high_zero,
                extent,
            ]
        } else {
            let pointer = if case >= 4 {
                s.m.int_const(i64t, -1)
            } else {
                let offset = s.m.int_const(i64t, i64::from(pointer >> 3));
                let kind = s.m.i32(pointer & 7);
                card_pointer(&mut s, b, address, offset, kind)
            };
            let low = s.m.cast(b, Cast::Trunc, pointer, i32t);
            let high = s.m.bin(b, Bin::LShr, pointer, k32);
            let high = s.m.cast(b, Cast::Trunc, high, i32t);
            vec![high_zero, sort, all_nodes, full, low, high, extent]
        };
        for f in origin.iter().chain(&DIRECTION).chain(&inverse) {
            args.push(s.m.f32(f.to_bits()));
        }
        let result = s.op(
            b,
            "bvh64IntersectRay",
            Attr::ReadOnly,
            found,
            OP_BVH64_INTERSECT_RAY,
            &args,
        );
        let mut store = vec![buffer, s.m.i32(NODE_PROBE_RESULT + 16 * case as u32), undef];
        let i1 = s.m.int(1);
        let missing = s.m.int_const(i1, i64::from(missing_triangle));
        store.extend(card_result(&mut s, b, missing, result));
        store.extend([s.m.i8(15), align]);
        s.op(
            b,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            s.t.void,
            140,
            &store,
        );
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}

/// Reads of [`card_load_probe`]: byte of the probe's nodes, dwords.
const CARD_LOADS: [(u32, u8); 3] = [(0, 4), (72, 3), (252, 1)];
pub const CARD_LOAD_CASES: usize = CARD_LOADS.len();
/// Where [`card_load_probe`] stores what it read, 16 bytes a read.
pub const CARD_LOAD_RESULT: u32 = 384;

/// Reads of the nodes [`node_probe_writer`] wrote, at the card's own
/// address of the buffer ([`OP_CARD_LOAD`], the address as the node probe
/// takes it); what was read goes to [`CARD_LOAD_RESULT`].
pub fn card_load_probe() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let b = s.entry;
    let buffer = s.root_uav_handle(0);
    let (i32t, res) = (s.t.i32, s.t.res_ret);
    let (undef, align) = (s.m.undef(i32t), s.m.i32(4));
    let (at, two) = (s.m.i32(NODE_PROBE_ADDRESS), s.m.i8(3));
    let address = s.op(
        b,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        res,
        139,
        &[buffer, at, undef, two, align],
    );
    let address: [_; 2] = std::array::from_fn(|k| {
        let f = s.m.extract(b, address, k as u32);
        s.m.cast(b, Cast::Bitcast, f, i32t)
    });
    let base = card_base(&mut s, b, address);
    let i64t = s.m.int(64);
    for (case, (byte, n)) in CARD_LOADS.into_iter().enumerate() {
        let offset = s.m.int_const(i64t, i64::from(byte));
        let va = s.m.bin(b, Bin::Add, base, offset);
        let read = card_load(&mut s, b, va, n);
        let mut store = vec![buffer, s.m.i32(CARD_LOAD_RESULT + 16 * case as u32), undef];
        store.extend(read);
        store.extend([s.m.i8((1u8 << n) - 1), align]);
        s.op(
            b,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            s.t.void,
            140,
            &store,
        );
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}

/// Whether [`card_load_probe`] read the nodes' own dwords (`results`: four
/// dwords a read from [`CARD_LOAD_RESULT`], those past the read 0).
pub fn card_load_probe_matches(results: &[[u32; 4]; CARD_LOAD_CASES]) -> bool {
    let words = node_probe_data();
    CARD_LOADS.iter().zip(results).all(|(&(byte, n), got)| {
        let at = byte as usize / 4;
        (0..4).all(|k| got[k] == if k < usize::from(n) { words[at + k] } else { 0 })
    })
}

pub fn node_probe_matches(results: &[[u32; 4]; NODE_PROBE_CASES]) -> bool {
    let [hit_num, hit_den, ..] = results[2].map(f32::from_bits);
    let [miss_num, miss_den, ..] = results[3].map(f32::from_bits);
    results[0] == NODE_PROBE_FOUND
        && results[1] == NODE_PROBE_FOUND
        && ((hit_num / hit_den) - 10.0).abs() < 0.001
        && (miss_num / miss_den) == f32::INFINITY
        && results[4] == [f32::INFINITY.to_bits(), 0, 0, 0]
        && results[5] == [bvh::NONE; 4]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_load_probe_matches_the_nodes_it_reads_and_nothing_else() {
        let words = node_probe_data();
        let mut right = [[0u32; 4]; CARD_LOAD_CASES];
        for (r, &(byte, n)) in right.iter_mut().zip(&CARD_LOADS) {
            let at = byte as usize / 4;
            r[..usize::from(n)].copy_from_slice(&words[at..at + usize::from(n)]);
        }
        assert!(card_load_probe_matches(&right));
        // A read of zeros (an address not reached), or one dword off.
        assert!(!card_load_probe_matches(&[[0; 4]; CARD_LOAD_CASES]));
        let mut off = right;
        off[1][0] = words[17];
        assert!(!card_load_probe_matches(&off));
        // The buffer's room: the reads stay inside the nodes and the results
        // inside the buffer, past the node probe's.
        assert!(CARD_LOADS.iter().all(|&(b, n)| b + 4 * u32::from(n) <= 256));
        let end = NODE_PROBE_RESULT + 16 * NODE_PROBE_CASES as u32;
        assert!(CARD_LOAD_RESULT >= end);
        assert!(CARD_LOAD_RESULT + 16 * CARD_LOAD_CASES as u32 <= NODE_PROBE_BYTES);
        assert!(!card_load_probe().is_empty());
    }

    #[test]
    fn mixed_probe_nodes_match_the_software_reference() {
        let words = node_probe_data();
        let ray = bvh::Ray::new([0.0; 3], DIRECTION, EXTENT);
        let mixed = |at, kind, ray: &bvh::Ray| {
            let mut node = [0; 28];
            let size = if kind == 5 { 28 } else { 16 };
            node[..size].copy_from_slice(&words[at..at + size]);
            bvh::intersect(&node, kind, ray, true)
        };
        let miss = bvh::Ray::new([0.0, 8.0, 0.0], DIRECTION, EXTENT);
        assert!(node_probe_matches(&[
            mixed(0, 5, &ray),
            mixed(32, 4, &ray),
            mixed(48, 0, &ray),
            mixed(48, 0, &miss),
            [f32::INFINITY.to_bits(), 0, 0, 0],
            [bvh::NONE; 4],
        ]));
    }
}
