//! What Windows linkers write into a program that changes each time it is
//! linked: the time of linking (in the COFF header and in every debug
//! directory entry), the checksum, and the identity of the PDB file (a GUID
//! and an age, or a hash with `/Brepro`). The same program linked in two
//! checkouts differs in these fields only; rustc names its PDB by file name
//! alone (`/PDBALTPATH:%_PDB%`), so no path differs.

/// Sets the fields that change with each link of the PE image in `bytes`
/// to zero. Leaves what it cannot read as it is.
pub(super) fn clear_link_stamps(bytes: &mut [u8]) {
    let _ = clear(bytes);
}

const DEBUG_DIRECTORY: usize = 6;
const DEBUG_ENTRY: usize = 28;
const CODEVIEW: u32 = 2;
const REPRO: u32 = 16;

fn clear(b: &mut [u8]) -> Option<()> {
    if !b.starts_with(b"MZ") {
        return None;
    }
    let pe = u32_at(b, 0x3c)? as usize;
    if b.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = u16_at(b, pe + 6)? as usize;
    zero(b, pe + 8, 4)?;
    let optional_size = u16_at(b, pe + 20)? as usize;
    let opt = pe + 24;
    let (count_at, dirs) = match u16_at(b, opt)? {
        0x10b => (opt + 92, opt + 96),
        0x20b => (opt + 108, opt + 112),
        _ => return None,
    };
    zero(b, opt + 64, 4)?;
    if (u32_at(b, count_at)? as usize) <= DEBUG_DIRECTORY {
        return Some(());
    }
    let rva = u32_at(b, dirs + DEBUG_DIRECTORY * 8)?;
    let size = u32_at(b, dirs + DEBUG_DIRECTORY * 8 + 4)? as usize;
    let table = opt + optional_size;
    let start = file_offset(b, table, sections, rva)?;
    for entry in (start..start + size).step_by(DEBUG_ENTRY) {
        zero(b, entry + 4, 4)?;
        let kind = u32_at(b, entry + 12)?;
        let len = u32_at(b, entry + 16)? as usize;
        let data = u32_at(b, entry + 24)? as usize;
        match kind {
            // RSDS 记录：签名 4 字节，GUID 16 字节，age 4 字节，之后是 PDB 文件名
            CODEVIEW if len >= 24 && b.get(data..data + 4)? == b"RSDS" => zero(b, data + 4, 20)?,
            REPRO => zero(b, data, len)?,
            _ => {}
        }
    }
    Some(())
}

/// Where in the file the image address `rva` is, by the section table of
/// `sections` entries at `table`.
fn file_offset(b: &[u8], table: usize, sections: usize, rva: u32) -> Option<usize> {
    (0..sections).find_map(|i| {
        let s = table + i * 40;
        let virtual_size = u32_at(b, s + 8)?;
        let address = u32_at(b, s + 12)?;
        let raw_size = u32_at(b, s + 16)?;
        let raw = u32_at(b, s + 20)?;
        if rva < address || rva - address >= virtual_size.max(raw_size) {
            return None;
        }
        Some(raw.checked_add(rva - address)? as usize)
    })
}

fn zero(b: &mut [u8], at: usize, len: usize) -> Option<()> {
    b.get_mut(at..at.checked_add(len)?)?.fill(0);
    Some(())
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PE32+ image with one section holding a debug directory of a
    /// CodeView entry and a repro entry.
    fn image(stamp: u8) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[..2].copy_from_slice(b"MZ");
        let pe = 0x80;
        b[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        b[pe..pe + 4].copy_from_slice(b"PE\0\0");
        b[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes());
        b[pe + 8..pe + 12].fill(stamp);
        let opt = pe + 24;
        let optional_size = 112 + 16 * 8;
        b[pe + 20..pe + 22].copy_from_slice(&(optional_size as u16).to_le_bytes());
        b[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        b[opt + 64..opt + 68].fill(stamp);
        b[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        let dirs = opt + 112;
        // 节：虚拟地址 0x1000，文件里从 0x300 开始
        let s = opt + optional_size;
        b[s + 8..s + 12].copy_from_slice(&0x100u32.to_le_bytes());
        b[s + 12..s + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        b[s + 16..s + 20].copy_from_slice(&0x100u32.to_le_bytes());
        b[s + 20..s + 24].copy_from_slice(&0x300u32.to_le_bytes());
        b[dirs + 48..dirs + 52].copy_from_slice(&0x1000u32.to_le_bytes());
        b[dirs + 52..dirs + 56].copy_from_slice(&(2 * DEBUG_ENTRY as u32).to_le_bytes());
        let entries: [(u32, usize, usize); 2] = [(CODEVIEW, 30, 0x340), (REPRO, 8, 0x380)];
        for (i, (kind, len, data)) in entries.into_iter().enumerate() {
            let e = 0x300 + i * DEBUG_ENTRY;
            b[e + 4..e + 8].fill(stamp);
            b[e + 12..e + 16].copy_from_slice(&kind.to_le_bytes());
            b[e + 16..e + 20].copy_from_slice(&(len as u32).to_le_bytes());
            b[e + 24..e + 28].copy_from_slice(&(data as u32).to_le_bytes());
        }
        b[0x340..0x344].copy_from_slice(b"RSDS");
        b[0x344..0x358].fill(stamp);
        b[0x358..0x35e].copy_from_slice(b"a.pdb\0");
        b[0x380..0x388].fill(stamp);
        b
    }

    #[test]
    fn images_linked_at_two_times_are_the_same_once_cleared() {
        let (mut a, mut b) = (image(1), image(2));
        assert_ne!(a, b);
        clear_link_stamps(&mut a);
        clear_link_stamps(&mut b);
        assert_eq!(a, b);
        assert_eq!(&a[0x358..0x35e], b"a.pdb\0");
    }

    #[test]
    fn other_files_are_left_as_they_are() {
        let mut elf = b"\x7fELF and the rest".to_vec();
        let copy = elf.clone();
        clear_link_stamps(&mut elf);
        assert_eq!(elf, copy);
        let mut truncated = image(1)[..0x120].to_vec();
        clear_link_stamps(&mut truncated);
    }
}
