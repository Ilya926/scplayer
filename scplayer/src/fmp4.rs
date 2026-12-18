//! Минимальный конвертер AAC из fragmented MP4 (HLS: init + .m4s) в поток ADTS.
//! Symphonia/rodio не умеют fMP4, зато умеют ADTS — так обходимся без ffmpeg.

use anyhow::{anyhow, bail, Result};

fn be32(b: &[u8], o: usize) -> Result<u32> {
    b.get(o..o + 4)
        .map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
        .ok_or_else(|| anyhow!("обрезанный MP4"))
}

/// (тип, начало бокса, начало payload, конец бокса)
fn boxes(b: &[u8]) -> Vec<([u8; 4], usize, usize, usize)> {
    let mut out = Vec::new();
    let mut o = 0usize;
    while o + 8 <= b.len() {
        let mut size = be32(b, o).unwrap_or(0) as usize;
        let t = [b[o + 4], b[o + 5], b[o + 6], b[o + 7]];
        let mut hdr = 8;
        if size == 1 && o + 16 <= b.len() {
            size = u64::from_be_bytes(b[o + 8..o + 16].try_into().unwrap()) as usize;
            hdr = 16;
        } else if size == 0 {
            size = b.len() - o;
        }
        if size < hdr || o + size > b.len() {
            break;
        }
        out.push((t, o, o + hdr, o + size));
        o += size;
    }
    out
}

fn find<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let (first, rest) = path.split_first()?;
    for (t, _, p, e) in boxes(b) {
        if &t == *first {
            let inner = &b[p..e];
            return if rest.is_empty() { Some(inner) } else { find(inner, rest) };
        }
    }
    None
}

pub struct Adts {
    profile: u8,
    freq_idx: u8,
    chan: u8,
}

impl Adts {
    /// Достаёт AudioSpecificConfig из esds в init-сегменте
    pub fn from_init(init: &[u8]) -> Result<Self> {
        let stsd = find(init, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"])
            .ok_or_else(|| anyhow!("в init нет stsd"))?;
        // stsd: version/flags(4) + entry_count(4), далее mp4a
        let entries = stsd.get(8..).ok_or_else(|| anyhow!("stsd пуст"))?;
        let (_, _, p, e) = boxes(entries)
            .into_iter()
            .find(|(t, ..)| t == b"mp4a")
            .ok_or_else(|| anyhow!("это не AAC (нет mp4a)"))?;
        let mp4a = &entries[p..e];
        // AudioSampleEntry: 28 байт до вложенных боксов
        let sub = mp4a.get(28..).ok_or_else(|| anyhow!("mp4a обрезан"))?;
        let (_, _, p, e) = boxes(sub)
            .into_iter()
            .find(|(t, ..)| t == b"esds")
            .ok_or_else(|| anyhow!("нет esds"))?;
        let esds = &sub[p + 4..e]; // пропускаем version/flags
        // ищем DecoderSpecificInfo (tag 0x05)
        let mut i = 0;
        while i + 2 < esds.len() {
            if esds[i] == 0x05 {
                let mut j = i + 1;
                let mut len = 0usize;
                while j < esds.len() {
                    let b = esds[j];
                    len = (len << 7) | (b & 0x7F) as usize;
                    j += 1;
                    if b & 0x80 == 0 {
                        break;
                    }
                }
                let asc = esds.get(j..j + len).ok_or_else(|| anyhow!("ASC обрезан"))?;
                if asc.len() < 2 {
                    bail!("ASC слишком короткий");
                }
                let aot = asc[0] >> 3;
                let freq_idx = ((asc[0] & 7) << 1) | (asc[1] >> 7);
                let chan = (asc[1] >> 3) & 0x0F;
                if aot == 0 || aot >= 31 || freq_idx >= 13 {
                    bail!("нестандартный AudioSpecificConfig (aot={aot}, freq={freq_idx})");
                }
                return Ok(Self { profile: aot - 1, freq_idx, chan });
            }
            i += 1;
        }
        bail!("в esds не найден AudioSpecificConfig")
    }

    fn header(&self, payload: usize) -> [u8; 7] {
        let len = payload + 7;
        [
            0xFF,
            0xF1,
            ((self.profile & 3) << 6) | (self.freq_idx << 2) | ((self.chan >> 2) & 1),
            ((self.chan & 3) << 6) | ((len >> 11) & 3) as u8,
            ((len >> 3) & 0xFF) as u8,
            (((len & 7) << 5) as u8) | 0x1F,
            0xFC,
        ]
    }

    /// Один сегмент (moof+mdat, возможно несколько пар) → ADTS-кадры
    pub fn convert(&self, seg: &[u8], out: &mut Vec<u8>) -> Result<()> {
        for (t, moof_start, p, e) in boxes(seg) {
            if &t != b"moof" {
                continue;
            }
            let moof = &seg[p..e];
            let traf = find(moof, &[b"traf"]).ok_or_else(|| anyhow!("нет traf"))?;
            let mut default_size = 0u32;
            let mut sizes: Vec<u32> = Vec::new();
            let mut data_off: Option<i32> = None;
            for (bt, _, bp, be_) in boxes(traf) {
                let body = &traf[bp..be_];
                if &bt == b"tfhd" {
                    let flags = be32(body, 0)? & 0x00FF_FFFF;
                    let mut o = 8; // version/flags + track_ID
                    if flags & 0x01 != 0 { o += 8; }
                    if flags & 0x02 != 0 { o += 4; }
                    if flags & 0x08 != 0 { o += 4; }
                    if flags & 0x10 != 0 { default_size = be32(body, o)?; }
                } else if &bt == b"trun" {
                    let flags = be32(body, 0)? & 0x00FF_FFFF;
                    let count = be32(body, 4)? as usize;
                    let mut o = 8;
                    if flags & 0x01 != 0 { data_off = Some(be32(body, o)? as i32); o += 4; }
                    if flags & 0x04 != 0 { o += 4; }
                    for _ in 0..count {
                        if flags & 0x100 != 0 { o += 4; }
                        if flags & 0x200 != 0 { sizes.push(be32(body, o)?); o += 4; } else { sizes.push(default_size); }
                        if flags & 0x400 != 0 { o += 4; }
                        if flags & 0x800 != 0 { o += 4; }
                    }
                }
            }
            let mut pos = match data_off {
                Some(d) => (moof_start as i64 + d as i64) as usize,
                None => e + 8, // сразу за заголовком mdat
            };
            for s in sizes {
                let s = s as usize;
                let frame = seg.get(pos..pos + s).ok_or_else(|| anyhow!("сэмпл за границей сегмента"))?;
                out.extend_from_slice(&self.header(s));
                out.extend_from_slice(frame);
                pos += s;
            }
        }
        Ok(())
    }
}
