use blake3;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"SMASK\x00\x01\x00";

#[derive(Clone, Copy, Debug)]
pub struct CasEntry {
    pub offset: u64,
    pub len: u32,
}

#[derive(Clone, Debug)]
pub enum Inst {
    Keep(u32),
    Patch { base_idx: u32, delta: Vec<u8> },
}

pub struct Smask {
    pub epoch_id: u32,
    pub base_epoch_id: u32,
    pub target_sha256: [u8; 32],
    pub dict: Vec<([u8; 32], CasEntry)>,
    pub instructions: Vec<Inst>,
    pub drops: Vec<[u8; 32]>,
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

impl Smask {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&self.epoch_id.to_le_bytes());
        body.extend_from_slice(&self.base_epoch_id.to_le_bytes());
        body.extend_from_slice(&self.target_sha256);

        body.extend_from_slice(&(self.dict.len() as u32).to_le_bytes());
        for (hash, entry) in &self.dict {
            body.extend_from_slice(hash);
            body.extend_from_slice(&entry.offset.to_le_bytes());
            body.extend_from_slice(&entry.len.to_le_bytes());
        }

        body.extend_from_slice(&(self.instructions.len() as u32).to_le_bytes());
        for inst in &self.instructions {
            match inst {
                Inst::Keep(idx) => {
                    body.push(0x01);
                    body.extend_from_slice(&idx.to_le_bytes());
                }
                Inst::Patch { base_idx, delta } => {
                    body.push(0x02);
                    body.extend_from_slice(&base_idx.to_le_bytes());
                    body.extend_from_slice(&(delta.len() as u32).to_le_bytes());
                    body.extend_from_slice(delta);
                }
            }
        }

        body.extend_from_slice(&(self.drops.len() as u32).to_le_bytes());
        for d in &self.drops {
            body.extend_from_slice(d);
        }

        let mut out = Vec::with_capacity(8 + body.len() + 32);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&body);
        let seal = blake3::hash(&out);
        out.extend_from_slice(seal.as_bytes());
        out
    }

    pub fn from_file(path: &Path) -> io::Result<Self> {
        let raw = fs::read(path)?;
        Self::from_bytes(&raw)
    }

    pub fn from_bytes(raw: &[u8]) -> io::Result<Self> {
        if raw.len() < 8 + 4 + 4 + 32 + 12 + 32 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Truncated .smask file"));
        }
        let is_legacy = &raw[0..8] == b"SMASK\x01\x00\x00";
        if &raw[0..8] != MAGIC && !is_legacy {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid .smask magic header"));
        }
        let payload_end = raw.len() - 32;
        let expected_seal = &raw[payload_end..];
        let actual_seal = blake3::hash(&raw[..payload_end]);
        if actual_seal.as_bytes() != expected_seal {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "BLAKE3 seal verification failed"));
        }

        let mut cur = &raw[8..payload_end];
        let epoch_id = read_u32(&mut cur)?;
        let base_epoch_id = read_u32(&mut cur)?;
        let mut target_sha256 = [0u8; 32];
        cur.read_exact(&mut target_sha256)?;

        let dict_len = read_u32(&mut cur)? as usize;
        let mut dict = Vec::with_capacity(dict_len.min(65536));
        for _ in 0..dict_len {
            let mut h = [0u8; 32];
            cur.read_exact(&mut h)?;
            let offset = read_u64(&mut cur)?;
            let len = read_u32(&mut cur)?;
            dict.push((h, CasEntry { offset, len }));
        }

        let inst_len = read_u32(&mut cur)? as usize;
        let mut instructions = Vec::with_capacity(inst_len.min(65536));
        for _ in 0..inst_len {
            let mut op = [0u8; 1];
            cur.read_exact(&mut op)?;
            match (op[0], is_legacy) {
                (0x01, false) | (0x00, true) => {
                    let idx = read_u32(&mut cur)?;
                    if (idx as usize) >= dict.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "KEEP index out of bounds"));
                    }
                    instructions.push(Inst::Keep(idx));
                }
                (0x02, false) => {
                    let base_idx = read_u32(&mut cur)?;
                    if (base_idx as usize) >= dict.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PATCH base_idx out of bounds"));
                    }
                    let d_len = read_u32(&mut cur)? as usize;
                    if d_len > cur.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PATCH delta length exceeds payload"));
                    }
                    let mut delta = vec![0u8; d_len];
                    cur.read_exact(&mut delta)?;
                    instructions.push(Inst::Patch { base_idx, delta });
                }
                (0x01, true) => {
                    let base_idx = read_u32(&mut cur)?;
                    if (base_idx as usize) >= dict.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PATCH base_idx out of bounds"));
                    }
                    let d_len = read_u32(&mut cur)? as usize;
                    if d_len > cur.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "PATCH delta length exceeds payload"));
                    }
                    let mut delta = vec![0u8; d_len];
                    cur.read_exact(&mut delta)?;
                    instructions.push(Inst::Patch { base_idx, delta });
                }
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Unknown instruction opcode")),
            }
        }

        let drop_len = read_u32(&mut cur)? as usize;
        let mut drops = Vec::with_capacity(drop_len.min(65536));
        for _ in 0..drop_len {
            let mut d = [0u8; 32];
            cur.read_exact(&mut d)?;
            drops.push(d);
        }

        if !cur.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Trailing unparsed bytes in .smask"));
        }

        Ok(Self {
            epoch_id,
            base_epoch_id,
            target_sha256,
            dict,
            instructions,
            drops,
        })
    }
}


