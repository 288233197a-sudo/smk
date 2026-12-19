// Контентно-зависимая 64-битная сигнатура (устойчива к вставкам и сдвигам байтов)
pub fn similarity_sketch(data: &[u8]) -> u64 {
    let mut mins = [u16::MAX; 4];
    if data.len() < 8 {
        return 0;
    }
    for w in data.windows(8) {
        let mut h = u64::from_le_bytes(w.try_into().unwrap());
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        let band = (h & 3) as usize;
        let val = (h >> 48) as u16;
        if val < mins[band] {
            mins[band] = val;
        }
    }
    (mins[0] as u64)
        | ((mins[1] as u64) << 16)
        | ((mins[2] as u64) << 32)
        | ((mins[3] as u64) << 48)
}

pub fn similarity_score(a: u64, b: u64) -> u32 {
    let mut matched = 0u32;
    for band in 0..4 {
        let va = ((a >> (band * 16)) & 0xFFFF) as u16;
        let vb = ((b >> (band * 16)) & 0xFFFF) as u16;
        if va == vb {
            matched += 1;
        }
    }
    if matched >= 2 {
        48 + matched * 4
    } else {
        matched * 16
    }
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

pub fn should_use_patch(base_len: usize, target_len: usize, delta: &[u8]) -> bool {
    // 1. Никогда не используем PATCH для совсем мелких чанков (< 512 B) — дешевле сохранить целиком
    if target_len < 512 || delta.len() >= target_len {
        return false;
    }
    let saved = target_len.saturating_sub(delta.len());
    // 2. Минимальная чистая экономия — хотя бы 128 байт (иначе накладные расходы в .smask не окупаются)
    if saved < 128 {
        return false;
    }
    // 3. Оцениваем CPU-стоимость реконструкции (считаем количество операций COPY/ADD в дельте)
    let mut pos = 0;
    let mut ops = 0usize;
    while pos < delta.len() {
        let tag = delta[pos];
        pos += 1;
        ops += 1;
        if tag == 0 {
            if pos + 8 > delta.len() { return false; }
            pos += 8;
        } else if tag == 1 {
            if pos + 4 > delta.len() { return false; }
            let l = u32::from_le_bytes(delta[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4 + l;
        } else {
            return false;
        }
    }
    // Если фрагментация слишком высокая (> 64 операций на чанк), требует более высокий выигрыш по месту (минимум 65%)
    let max_ratio_pct = if ops > 64 { 35 } else if base_len > 128 * 1024 { 45 } else { 55 };
    delta.len() * 100 <= target_len * max_ratio_pct
}



