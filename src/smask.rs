use std::fs;
use std::io;
use std::path::Path;

pub const MAGIC: &[u8; 6] = b"SMASK\x01";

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

impl Smask {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&self.epoch_id.to_le_bytes());
        buf.extend_from_slice(&self.base_epoch_id.to_le_bytes());
        buf.extend_from_slice(&self.target_sha256);
        buf.extend_from_slice(&(self.dict.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(self.instructions.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(self.drops.len() as u32).to_le_bytes());

        for (hash, entry) in &self.dict {
            buf.extend_from_slice(hash);
            buf.extend_from_slice(&entry.len.to_le_bytes());
            buf.extend_from_slice(&entry.offset.to_le_bytes());
        }

        for inst in &self.instructions {
            match inst {
                Inst::Keep(idx) => {
                    buf.push(0x01);
                    buf.extend_from_slice(&idx.to_le_bytes());
                }
                Inst::Patch { base_idx, delta } => {
                    buf.push(0x02);
                    buf.extend_from_slice(&base_idx.to_le_bytes());
                    buf.extend_from_slice(&(delta.len() as u32).to_le_bytes());
                    buf.extend_from_slice(delta);
                }
            }
        }

        for hash in &self.drops {
            buf.extend_from_slice(hash);
        }
        buf.extend_from_slice(blake3::hash(&buf).as_bytes());
        buf
    }

    pub fn from_file(path: &Path) -> io::Result<Self> {
        let data = fs::read(path)?;
        if data.len() < 90 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Битый .smask"));
        }
        let (body, footer) = data.split_at(data.len() - 32);
        if blake3::hash(body).as_bytes() != footer {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Ошибка BLAKE3 .smask"));
        }
        if &body[0..6] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Неверный Magic"));
        }

        let epoch_id = u32::from_le_bytes(body[6..10].try_into().unwrap());
        let base_epoch_id = u32::from_le_bytes(body[10..14].try_into().unwrap());
        let mut target_sha256 = [0u8; 32];
        target_sha256.copy_from_slice(&body[14..46]);

        let dict_count = u32::from_le_bytes(body[46..50].try_into().unwrap()) as usize;
        let inst_count = u32::from_le_bytes(body[50..54].try_into().unwrap()) as usize;
        let drop_count = u32::from_le_bytes(body[54..58].try_into().unwrap()) as usize;

        let mut cur = 58;
        let mut dict = Vec::with_capacity(dict_count);
        for _ in 0..dict_count {
            let mut h = [0u8; 32];
            h.copy_from_slice(&body[cur..cur + 32]);
            let len = u32::from_le_bytes(body[cur + 32..cur + 36].try_into().unwrap());
            let offset = u64::from_le_bytes(body[cur + 36..cur + 44].try_into().unwrap());
            dict.push((h, CasEntry { offset, len }));
            cur += 44;
        }

        let mut instructions = Vec::with_capacity(inst_count);
        for _ in 0..inst_count {
            let opcode = body[cur];
            cur += 1;
            match opcode {
                0x01 => {
                    let idx = u32::from_le_bytes(body[cur..cur + 4].try_into().unwrap());
                    cur += 4;
                    instructions.push(Inst::Keep(idx));
                }
                0x02 => {
                    let base_idx = u32::from_le_bytes(body[cur..cur + 4].try_into().unwrap());
                    let d_len = u32::from_le_bytes(body[cur + 4..cur + 8].try_into().unwrap()) as usize;
                    cur += 8;
                    let delta = body[cur..cur + d_len].to_vec();
                    cur += d_len;
                    instructions.push(Inst::Patch { base_idx, delta });
                }
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Неизвестный опкод")),
            }
        }

        let mut drops = Vec::with_capacity(drop_count);
        for _ in 0..drop_count {
            let mut h = [0u8; 32];
            h.copy_from_slice(&body[cur..cur + 32]);
            drops.push(h);
            cur += 32;
        }

        Ok(Self { epoch_id, base_epoch_id, target_sha256, dict, instructions, drops })
    }
}
