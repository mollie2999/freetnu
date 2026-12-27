//! Memory for the C code in the kernel itself (kern_malloc.c, uvm_glue.c,
//! bus_dma.c).
use crate::mm::{contig, devmap::Cache, kva, pmm};
use core::ffi::c_int;

#[no_mangle]
pub extern "C" fn freetnu_kva_alloc(pages: usize) -> u64 { kva::alloc(pages as u64).unwrap_or(0) }
#[no_mangle]
pub extern "C" fn freetnu_kva_free(va: u64, pages: usize) { kva::unmap(va, pages as u64 * 4096); kva::free(va, pages as u64); }
#[no_mangle]
pub extern "C" fn freetnu_kva_map(va: u64, pa: u64, write: c_int, c: c_int) -> c_int { kva::map(va, pa, write != 0, match c { 1 => Cache::Wc, 2 => Cache::Uc, _ => Cache::Wb }) as c_int }
#[no_mangle]
pub extern "C" fn freetnu_kva_unmap(va: u64, len: usize) { kva::unmap(va, len as u64); }
#[no_mangle]
pub extern "C" fn freetnu_contig_alloc(pages: usize, align: usize, high: u64) -> u64 { contig::alloc(pages, align.max(1), high).unwrap_or(0) }
/// 1 if the run was from `freetnu_contig_alloc` (and is free now), 0 if it
/// is from the arena below 4 GiB.
#[no_mangle]
pub extern "C" fn freetnu_contig_free(pa: u64, pages: usize) -> c_int {
    if pmm::low_owns(pa) { return 0; }
    for i in 0..pages as u64 { contig::free_page(pa + i * 4096); }
    1
}
