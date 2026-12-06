use crate::{VectorSize, util};

pub fn copy_x(src_spc: u64, src_val: u64, mask_spc: u64, mask_val: u64) -> (u64, u64) {
    let copy_mask = !mask_spc & !mask_val;

    // SPC = (SRC (SPC) & !COPY) | (0 & COPY)
    //     = SRC (SPC) & !COPY
    let spc = src_spc & !copy_mask;
    // VAL = (SRC (VAL) & !COPY) | (0 & COPY)
    //     = SRC (VAL) & !COPY
    let val = src_val & !copy_mask;

    (spc, val)
}
pub fn copy_z(src_spc: u64, src_val: u64, mask_spc: u64, mask_val: u64) -> (u64, u64) {
    let copy_mask = !mask_spc & mask_val;

    // SPC = (SRC (SPC) & !COPY) | (0 & COPY)
    //     = SRC (SPC) & !COPY
    let spc = src_spc & !copy_mask;
    // VAL = (SRC (VAL) & !COPY) | (1 & COPY)
    //     = (SRC (VAL) & !COPY) | COPY
    //     = (SRC (VAL) | COPY) & (!COPY | COPY)
    //     = SRC (VAL) | COPY
    let val = src_val | copy_mask;

    (spc, val)
}

pub fn fv_l_copy_x_sep(
    dst: &mut [u64],
    src_spc: &[u64],
    src_val: &[u64],
    mask_spc: &[u64],
    mask_val: &[u64],
) {
    let nwords = dst.len() / 2;
    assert!(
        nwords == src_spc.len()
            && nwords == src_val.len()
            && nwords == mask_spc.len()
            && nwords == mask_val.len()
    );
    for i in 0..nwords {
        (dst[i], dst[nwords + i]) = copy_x(src_spc[i], src_val[i], mask_spc[i], mask_val[i]);
    }
}
pub fn fv_l_copy_z_sep(
    dst: &mut [u64],
    src_spc: &[u64],
    src_val: &[u64],
    mask_spc: &[u64],
    mask_val: &[u64],
) {
    let nwords = dst.len() / 2;
    assert!(
        nwords == src_spc.len()
            && nwords == src_val.len()
            && nwords == mask_spc.len()
            && nwords == mask_val.len()
    );
    for i in 0..nwords {
        (dst[i], dst[nwords + i]) = copy_z(src_spc[i], src_val[i], mask_spc[i], mask_val[i]);
    }
}
pub fn fv_tv_l_copy_x(
    dst: &mut [u64],
    src: &[u64],
    mask_spc: &[u64],
    mask_val: &[u64],
    _size: VectorSize,
) {
    let nwords = dst.len() / 2;
    assert!(nwords == src.len() && nwords == mask_spc.len() && nwords == mask_val.len());
    for i in 0..nwords {
        (dst[i], dst[nwords + i]) = copy_x(u64::MAX, src[i], mask_spc[i], mask_val[i]);
    }
}
pub fn fv_tv_l_copy_z(
    dst: &mut [u64],
    src: &[u64],
    mask_spc: &[u64],
    mask_val: &[u64],
    size: VectorSize,
) {
    let nwords = dst.len() / 2;
    assert!(nwords == src.len() && nwords == mask_spc.len() && nwords == mask_val.len());
    for i in 0..nwords - 1 {
        (dst[i], dst[nwords + i]) = copy_z(u64::MAX, src[i], mask_spc[i], mask_val[i]);
    }
    let rem_size = util::saturating_rem(size.get(), 64);
    (dst[nwords - 1], dst[2 * nwords - 1]) = copy_z(
        1u64.unbounded_shl(rem_size).wrapping_sub(1),
        src[nwords - 1],
        mask_spc[nwords - 1],
        mask_val[nwords - 1],
    );
}
