//! LZO1X, unpacking only, as Btrfs has it in its files.
type R<T> = Result<T, &'static str>;
const BAD: &str = "damaged data (LZO)";

/// Unpacks `src` to the end of `out`, which grows to `max` bytes at most.
pub fn unpack(src: &[u8], out: &mut alloc::vec::Vec<u8>, max: usize) -> R<()> {
    let base = out.len();
    let mut i = 0;
    let byte = |i: &mut usize| -> R<usize> { let b = *src.get(*i).ok_or(BAD)?; *i += 1; Ok(b as usize) };
    // a length that did not fit: each zero is 255 more
    let long = |i: &mut usize, first: usize| -> R<usize> { let mut n = first; loop { let b = byte(i)?; if b != 0 { return Ok(n + b); } n += 255; if n > 1 << 20 { return Err(BAD); } } };
    let plain = |i: &mut usize, n: usize, out: &mut alloc::vec::Vec<u8>| -> R<()> { let s = src.get(*i..*i + n).ok_or(BAD)?; if out.len() - base + n > max { return Err(BAD); } out.extend_from_slice(s); *i += n; Ok(()) };
    let back = |far: usize, n: usize, out: &mut alloc::vec::Vec<u8>| -> R<()> {
        if far > out.len() - base || out.len() - base + n > max { return Err(BAD); }
        let from = out.len() - far;
        if far >= n { out.extend_from_within(from..from + n); } else { for k in 0..n { let b = out[from + k]; out.push(b); } }
        Ok(())
    };
    // how many plain bytes came last: 0, 1 to 3, or 4 for more
    let mut state = 0;
    let first = *src.first().ok_or(BAD)? as usize;
    if first > 17 { i = 1; plain(&mut i, first - 17, out)?; state = (first - 17).min(4); }
    loop {
        let t = byte(&mut i)?;
        let next;
        if t < 16 {
            if state == 0 { let n = if t == 0 { long(&mut i, 18)? } else { t + 3 }; plain(&mut i, n, out)?; state = 4; continue; }
            let h = byte(&mut i)?;
            next = t & 3;
            if state == 4 { back(2049 + (t >> 2) + (h << 2), 3, out)?; } else { back(1 + (t >> 2) + (h << 2), 2, out)?; }
        } else if t >= 64 {
            let h = byte(&mut i)?;
            next = t & 3;
            back(1 + (t >> 2 & 7) + (h << 3), (t >> 5) + 1, out)?;
        } else {
            let n = if t >= 32 { if t & 31 == 0 { long(&mut i, 33)? } else { (t & 31) + 2 } } else if t & 7 == 0 { long(&mut i, 9)? } else { (t & 7) + 2 };
            let d = byte(&mut i)? | byte(&mut i)? << 8;
            next = d & 3;
            if t >= 32 { back(1 + (d >> 2), n, out)?; } else {
                let far = (t & 8) << 11 | d >> 2;
                // the end
                if far == 0 { return if n == 3 { Ok(()) } else { Err(BAD) }; }
                back(far + 16384, n, out)?;
            }
        }
        plain(&mut i, next, out)?;
        state = next;
    }
}
