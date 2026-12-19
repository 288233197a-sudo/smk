// Контентно-зависимая 64-битная сигнатура (устойчива к вставкам и сдвигам байтов)
pub fn similarity_sketch(data: &[u8]) -> u64 {
    if data.len() < 16 {
        return 0;
    }
    let mut sketch: u64 = 0;
    for win in data.windows(8) {
        let word = u64::from_le_bytes(win.try_into().unwrap());
        // Берём только якоря, зависящие от самих данных (~1 окно на 256 байт)
        if (word & 0xFF) == 0xAA {
            sketch ^= word.rotate_left((word >> 58) as u32);
        }
    }
    sketch
}

pub fn similarity_score(a: u64, b: u64) -> u32 {
    64 - (a ^ b).count_ones()
}

pub fn encode_delta(base: &[u8], target: &[u8]) -> Vec<u8> {
    let max_pref = base.len().min(target.len());
    let mut pref = 0;
    while pref < max_pref && base[pref] == target[pref] {
        pref += 1;
    }

    let max_suff = (base.len() - pref).min(target.len() - pref);
    let mut suff = 0;
    while suff < max_suff && base[base.len() - 1 - suff] == target[target.len() - 1 - suff] {
        suff += 1;
    }

    let mid = &target[pref..target.len() - suff];
    let mut out = Vec::with_capacity(8 + mid.len());
    out.extend_from_slice(&(pref as u32).to_le_bytes());
    out.extend_from_slice(&(suff as u32).to_le_bytes());
    out.extend_from_slice(mid);
    out
}

pub fn apply_delta(base: &[u8], delta: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
    if delta.len() < 8 {
        return Err("Повреждённая дельта PATCH");
    }
    let pref = u32::from_le_bytes(delta[0..4].try_into().unwrap()) as usize;
    let suff = u32::from_le_bytes(delta[4..8].try_into().unwrap()) as usize;
    let mid = &delta[8..];

    if pref + suff > base.len() {
        return Err("Некорректные границы PATCH");
    }

    out.clear();
    out.extend_from_slice(&base[..pref]);
    out.extend_from_slice(mid);
    out.extend_from_slice(&base[base.len() - suff..]);
    Ok(())
}
