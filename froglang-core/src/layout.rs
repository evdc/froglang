//! How one list element is stored (`plans/LAYOUT.md`).
//!
//! No program can hold the address of an element or of a field inside one, so
//! the layout is free to choose. It is a pure function of the element's leaf
//! types, computed on both sides that know them: codegen, and the host boundary
//! (`crate::host`) from a Rust type's `leaves()`. The runtime is type-blind and
//! sees only `size` and `ptrs`, which every list carries in its header.

use crate::codegen::is_heap_ty;
use crate::frontend::typeck::Type;

/// The bytes a leaf takes in an element. Always a power of two, and always the
/// size of the leaf's Cranelift type, so a leaf is loaded and stored directly.
pub fn leaf_width(leaf: &Type) -> usize {
    match leaf {
        Type::Bool | Type::Byte => 1,
        _ => 8,
    }
}

/// Where each leaf of a list element is, in bytes from the element's start.
///
/// Leaves are placed pointers first, then by decreasing width, and in
/// declaration order within a group. Every leaf is then aligned with no padding
/// between leaves, and the first `ptrs` words are exactly the ones that can own
/// an object (`Heap::for_each_slot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElemLayout {
    /// Bytes from one element to the next. Never 0: an element with no leaves
    /// (`data E()`) still takes a byte.
    pub size: usize,
    /// How many leading words are pointer columns.
    pub ptrs: usize,
    /// `(offset, width)` of each leaf, in the order the leaves were given.
    leaves: Vec<(usize, usize)>,
}

impl ElemLayout {
    pub fn of<'a>(leaf_types: impl IntoIterator<Item = &'a Type>) -> Self {
        let types: Vec<&Type> = leaf_types.into_iter().collect();
        let mut order: Vec<usize> = (0..types.len()).collect();
        order.sort_by_key(|&i| (!is_heap_ty(types[i]), std::cmp::Reverse(leaf_width(types[i]))));

        let mut leaves = vec![(0, 0); types.len()];
        let (mut end, mut align) = (0usize, 1usize);
        for i in order {
            let width = leaf_width(types[i]);
            leaves[i] = (end, width);
            end += width;
            align = align.max(width);
        }
        ElemLayout {
            size: end.next_multiple_of(align).max(1),
            ptrs: types.iter().filter(|t| is_heap_ty(t)).count(),
            leaves,
        }
    }

    /// The byte offset of leaf `i`.
    pub fn offset(&self, i: usize) -> i32 { self.leaves[i].0 as i32 }

    /// Read an element's leaves as wire words (`codegen::to_i64_repr`).
    ///
    /// # Safety
    /// `elem` must point at an element of this layout.
    pub unsafe fn read(&self, elem: *const u8, out: &mut [i64]) {
        for (&(offset, width), slot) in self.leaves.iter().zip(out) {
            let p = elem.add(offset);
            *slot = if width == 1 { *p as i64 } else { *(p as *const i64) };
        }
    }

    /// Write an element's leaves from wire words, the inverse of `read`.
    ///
    /// # Safety
    /// `elem` must point at room for an element of this layout.
    pub unsafe fn write(&self, elem: *mut u8, slots: &[i64]) {
        for (&(offset, width), &slot) in self.leaves.iter().zip(slots) {
            let p = elem.add(offset);
            if width == 1 { *p = slot as u8 } else { *(p as *mut i64) = slot }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offsets(l: &ElemLayout) -> Vec<i32> { (0..l.leaves.len()).map(|i| l.offset(i)).collect() }

    #[test]
    fn one_leaf_is_as_wide_as_its_type() {
        for (ty, size, ptrs) in [(Type::Int, 8, 0), (Type::Float, 8, 0), (Type::Bool, 1, 0), (Type::Byte, 1, 0), (Type::Str, 8, 1)] {
            let l = ElemLayout::of([&ty]);
            assert_eq!((l.size, l.ptrs, offsets(&l)), (size, ptrs, vec![0]), "{ty}");
        }
    }

    #[test]
    fn pointers_come_first_and_narrow_leaves_last() {
        let l = ElemLayout::of(&[Type::Bool, Type::Str, Type::Int, Type::Byte, Type::list(Type::Int)]);
        assert_eq!(offsets(&l), [24, 0, 16, 25, 8]);
        assert_eq!((l.size, l.ptrs), (32, 2));
    }

    #[test]
    fn narrow_leaves_alone_need_no_padding() {
        assert_eq!(ElemLayout::of(&[Type::Bool, Type::Byte, Type::Byte]).size, 3);
    }

    #[test]
    fn an_element_with_no_leaves_still_takes_room() {
        assert_eq!(ElemLayout::of(&[]), ElemLayout { size: 1, ptrs: 0, leaves: vec![] });
    }

    #[test]
    fn read_inverts_write() {
        let l = ElemLayout::of(&[Type::Bool, Type::Int, Type::Byte]);
        let mut buf = [0i64; 2];
        let mut out = [0i64; 3];
        unsafe {
            l.write(buf.as_mut_ptr() as *mut u8, &[1, -7, 255]);
            l.read(buf.as_ptr() as *const u8, &mut out);
        }
        assert_eq!(out, [1, -7, 255]);
    }
}
