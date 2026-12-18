//! 纯 Rust 无损 MP4 重封装拼接器（无外部 `ffmpeg` 依赖，支持 Android / iOS / 桌面兜底）。
//!
//! 特点：
//! - 仅将 `moov` 元数据读入内存，`mdat` 按 256 KB 分块流式拷贝，移动端低内存可用；
//! - 输出严格 `+faststart` 布局（`ftyp` + `moov` 在文件头，`mdat` 在后），支持超过 4 GB 的 `co64`；
//! - 合并前校验所有分集的轨道结构、编码格式、分辨率、采样率、声道数与 timescale 一致性；
//! - 支持按集回调进度（`completed_episodes / total_episodes / bytes_written / total_bytes`）。

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAX_MOOV_BYTES: u64 = 64 * 1024 * 1024;
const COPY_BUF_BYTES: usize = 256 * 1024;

#[inline]
const fn tag(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const T_FTYP: u32 = tag(b"ftyp");
const T_MOOV: u32 = tag(b"moov");
const T_MOOF: u32 = tag(b"moof");
const T_MVEX: u32 = tag(b"mvex");
const T_TRAK: u32 = tag(b"trak");
const T_TKHD: u32 = tag(b"tkhd");
const T_MDIA: u32 = tag(b"mdia");
const T_MDHD: u32 = tag(b"mdhd");
const T_HDLR: u32 = tag(b"hdlr");
const T_MINF: u32 = tag(b"minf");
const T_VMHD: u32 = tag(b"vmhd");
const T_SMHD: u32 = tag(b"smhd");
const T_DINF: u32 = tag(b"dinf");
const T_STBL: u32 = tag(b"stbl");
const T_STSD: u32 = tag(b"stsd");
const T_STTS: u32 = tag(b"stts");
const T_CTTS: u32 = tag(b"ctts");
const T_STSS: u32 = tag(b"stss");
const T_STSZ: u32 = tag(b"stsz");
const T_STSC: u32 = tag(b"stsc");
const T_STCO: u32 = tag(b"stco");
const T_CO64: u32 = tag(b"co64");
const T_VIDE: u32 = tag(b"vide");
const T_SOUN: u32 = tag(b"soun");

#[derive(Debug, Clone, Copy)]
pub struct MergeProgress {
    pub completed_episodes: usize,
    pub total_episodes: usize,
    pub bytes_written: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Copy)]
struct BoxRef {
    start: usize,
    pay_start: usize,
    end: usize,
    typ: u32,
}

#[inline]
fn u16_be(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}

#[inline]
fn u32_be(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

#[inline]
fn i32_be(d: &[u8], o: usize) -> i32 {
    i32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

#[inline]
fn u64_be(d: &[u8], o: usize) -> u64 {
    u64::from_be_bytes([
        d[o],
        d[o + 1],
        d[o + 2],
        d[o + 3],
        d[o + 4],
        d[o + 5],
        d[o + 6],
        d[o + 7],
    ])
}

fn fourcc_str(t: u32) -> String {
    let b = t.to_be_bytes();
    b.iter()
        .map(|&c| if c.is_ascii_graphic() { c as char } else { '?' })
        .collect()
}

fn parse_boxes(d: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut i = start;
    while i + 8 <= end {
        let sz32 = u32_be(d, i) as u64;
        let typ = u32_be(d, i + 4);
        let (size, hdr) = if sz32 == 1 {
            if i + 16 > end {
                break;
            }
            (u64_be(d, i + 8), 16usize)
        } else if sz32 == 0 {
            ((end - i) as u64, 8usize)
        } else {
            (sz32, 8usize)
        };
        if size < hdr as u64 {
            break;
        }
        let next = (i as u64).saturating_add(size).min(end as u64) as usize;
        if next <= i {
            break;
        }
        out.push(BoxRef {
            start: i,
            pay_start: i + hdr,
            end: next,
            typ,
        });
        i = next;
    }
    out
}

fn find_box(d: &[u8], start: usize, end: usize, typ: u32) -> Option<BoxRef> {
    parse_boxes(d, start, end).into_iter().find(|b| b.typ == typ)
}

#[derive(Clone)]
struct TrackMeta {
    handler: u32, // T_VIDE or T_SOUN
    codec: u32,
    width: u16,
    height: u16,
    channel_count: u16,
    sample_rate: u32,
    timescale: u32,
    language: u16,
    tkhd_flags: u32,
    tkhd_volume: u16,
    tkhd_matrix: [u8; 36],
    tkhd_width_fp: u32,
    tkhd_height_fp: u32,
    hdlr_raw: Vec<u8>,
    media_hdr_raw: Vec<u8>, // vmhd or smhd raw box
    dinf_raw: Vec<u8>,
    stsd_raw: Vec<u8>,
    stts: Vec<(u32, u32)>,
    ctts: Option<(u8, Vec<(u32, i32)>)>,
    stss: Option<Vec<u32>>,
    sample_sizes: Vec<u32>,
    chunks: Vec<SourceChunk>,
}

#[derive(Clone, Copy)]
struct SourceChunk {
    file_offset: u64,
    byte_len: u64,
    sample_count: u32,
    sample_desc_index: u32,
}

struct ParsedEpisode {
    ftyp_raw: Option<Vec<u8>>,
    tracks: Vec<TrackMeta>,
}

struct TopBoxes {
    ftyp_raw: Option<Vec<u8>>,
    moov_raw: Vec<u8>,
    file_len: u64,
    has_moof: bool,
}

fn read_top_boxes(path: &Path) -> Result<TopBoxes, String> {
    let mut f = File::open(path).map_err(|e| format!("打开分集文件失败: {e}"))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("读取分集文件信息失败: {e}"))?
        .len();
    let mut pos = 0u64;
    let mut ftyp_raw: Option<Vec<u8>> = None;
    let mut moov_raw: Option<Vec<u8>> = None;
    let mut has_moof = false;

    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("定位 MP4 Box 失败: {e}"))?;
        f.read_exact(&mut hdr[..8])
            .map_err(|e| format!("读取 MP4 Box 头失败: {e}"))?;
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let (size, hdr_len) = if sz32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            f.read_exact(&mut hdr[8..16])
                .map_err(|e| format!("读取 64 位 MP4 Box 头失败: {e}"))?;
            (
                u64::from_be_bytes([
                    hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                ]),
                16u64,
            )
        } else if sz32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (sz32, 8u64)
        };
        if size < hdr_len || pos.saturating_add(size) > file_len {
            break;
        }
        if typ == T_MOOF {
            has_moof = true;
        } else if typ == T_FTYP && ftyp_raw.is_none() && size <= 4096 {
            f.seek(SeekFrom::Start(pos))
                .map_err(|e| format!("读取 ftyp 失败: {e}"))?;
            let mut buf = vec![0u8; size as usize];
            f.read_exact(&mut buf)
                .map_err(|e| format!("读取 ftyp 内容失败: {e}"))?;
            ftyp_raw = Some(buf);
        } else if typ == T_MOOV && moov_raw.is_none() {
            if size > MAX_MOOV_BYTES {
                return Err("MP4 moov 元数据过大，无法安全解析".into());
            }
            f.seek(SeekFrom::Start(pos))
                .map_err(|e| format!("读取 moov 失败: {e}"))?;
            let mut buf = vec![0u8; size as usize];
            f.read_exact(&mut buf)
                .map_err(|e| format!("读取 moov 内容失败: {e}"))?;
            moov_raw = Some(buf);
        }
        pos = pos.saturating_add(size);
    }

    let moov_raw =
        moov_raw.ok_or_else(|| "MP4 缺少 moov 元数据，文件可能未下载完整".to_string())?;
    Ok(TopBoxes {
        ftyp_raw,
        moov_raw,
        file_len,
        has_moof,
    })
}

fn parse_episode(path: &Path) -> Result<ParsedEpisode, String> {
    let TopBoxes {
        ftyp_raw,
        moov_raw: moov_buf,
        file_len,
        has_moof,
    } = read_top_boxes(path)?;
    let moov_boxes = parse_boxes(&moov_buf, 0, moov_buf.len());
    let moov = moov_boxes
        .into_iter()
        .find(|b| b.typ == T_MOOV)
        .ok_or_else(|| "无效的 moov 结构".to_string())?;

    let has_mvex = find_box(&moov_buf, moov.pay_start, moov.end, T_MVEX).is_some();

    let mut tracks = Vec::new();
    for tb in parse_boxes(&moov_buf, moov.pay_start, moov.end) {
        if tb.typ != T_TRAK {
            continue;
        }
        if let Some(tr) = parse_track(file_len, &moov_buf, tb)? {
            tracks.push(tr);
        }
    }

    if tracks.is_empty() {
        if has_moof || has_mvex {
            return Err("不支持分片格式（fMP4 / moof）原生重封装，请使用标准 MP4 或 ffmpeg".into());
        }
        return Err("MP4 未包含可合并的音视频轨道".into());
    }
    if (has_moof || has_mvex) && tracks.iter().all(|t| t.sample_sizes.is_empty()) {
        return Err("不支持分片格式（fMP4 / moof）原生重封装，请使用标准 MP4 或 ffmpeg".into());
    }

    // 统一按 vide 在前、soun 在后的顺序排列，避免不同集轨道顺序差异导致误判
    tracks.sort_by_key(|t| if t.handler == T_VIDE { 0u8 } else { 1u8 });

    Ok(ParsedEpisode { ftyp_raw, tracks })
}

fn parse_track(
    file_len: u64,
    d: &[u8],
    trak: BoxRef,
) -> Result<Option<TrackMeta>, String> {
    let mdia = match find_box(d, trak.pay_start, trak.end, T_MDIA) {
        Some(b) => b,
        None => return Ok(None),
    };
    let hdlr = match find_box(d, mdia.pay_start, mdia.end, T_HDLR) {
        Some(b) => b,
        None => return Ok(None),
    };
    if hdlr.pay_start + 12 > hdlr.end {
        return Ok(None);
    }
    let handler = u32_be(d, hdlr.pay_start + 8);
    if handler != T_VIDE && handler != T_SOUN {
        return Ok(None);
    }

    // tkhd
    let mut tkhd_flags = 0x000003u32;
    let mut tkhd_volume = if handler == T_SOUN { 0x0100u16 } else { 0u16 };
    let mut tkhd_matrix = [
        0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0x40, 0, 0, 0,
    ];
    let mut tkhd_width_fp = 0u32;
    let mut tkhd_height_fp = 0u32;
    if let Some(tkhd) = find_box(d, trak.pay_start, trak.end, T_TKHD) {
        if tkhd.pay_start + 4 <= tkhd.end {
            let ver = d[tkhd.pay_start];
            tkhd_flags = ((d[tkhd.pay_start + 1] as u32) << 16)
                | ((d[tkhd.pay_start + 2] as u32) << 8)
                | (d[tkhd.pay_start + 3] as u32);
            let off_after_dur = if ver == 1 {
                tkhd.pay_start + 4 + 8 + 8 + 4 + 4 + 8
            } else {
                tkhd.pay_start + 4 + 4 + 4 + 4 + 4 + 4
            };
            // reserved(8) + layer(2) + alt_group(2) + volume(2) + reserved(2) + matrix(36) + width(4) + height(4)
            if off_after_dur + 60 <= tkhd.end {
                tkhd_volume = u16_be(d, off_after_dur + 12);
                tkhd_matrix.copy_from_slice(&d[off_after_dur + 16..off_after_dur + 52]);
                tkhd_width_fp = u32_be(d, off_after_dur + 52);
                tkhd_height_fp = u32_be(d, off_after_dur + 56);
            }
        }
    }

    // mdhd
    let mdhd = find_box(d, mdia.pay_start, mdia.end, T_MDHD)
        .ok_or_else(|| "轨道缺少 mdhd".to_string())?;
    if mdhd.pay_start + 20 > mdhd.end {
        return Err("mdhd 长度异常".into());
    }
    let mdhd_ver = d[mdhd.pay_start];
    let (timescale, language) = if mdhd_ver == 1 {
        if mdhd.pay_start + 34 > mdhd.end {
            return Err("mdhd(v1) 长度异常".into());
        }
        (u32_be(d, mdhd.pay_start + 20), u16_be(d, mdhd.pay_start + 32))
    } else {
        if mdhd.pay_start + 22 > mdhd.end {
            return Err("mdhd(v0) 长度异常".into());
        }
        (u32_be(d, mdhd.pay_start + 12), u16_be(d, mdhd.pay_start + 20))
    };
    if timescale == 0 {
        return Err("轨道 timescale 为 0".into());
    }

    let minf = find_box(d, mdia.pay_start, mdia.end, T_MINF)
        .ok_or_else(|| "轨道缺少 minf".to_string())?;
    let media_hdr_raw = find_box(
        d,
        minf.pay_start,
        minf.end,
        if handler == T_VIDE { T_VMHD } else { T_SMHD },
    )
    .map(|b| d[b.start..b.end].to_vec())
    .unwrap_or_else(|| {
        if handler == T_VIDE {
            default_vmhd()
        } else {
            default_smhd()
        }
    });
    let dinf_raw = find_box(d, minf.pay_start, minf.end, T_DINF)
        .map(|b| d[b.start..b.end].to_vec())
        .unwrap_or_else(default_dinf);

    let stbl = find_box(d, minf.pay_start, minf.end, T_STBL)
        .ok_or_else(|| "轨道缺少 stbl".to_string())?;

    // stsd
    let stsd = find_box(d, stbl.pay_start, stbl.end, T_STSD)
        .ok_or_else(|| "轨道缺少 stsd".to_string())?;
    if stsd.pay_start + 16 > stsd.end {
        return Err("stsd 长度异常".into());
    }
    let entry_start = stsd.pay_start + 8;
    let entry_boxes = parse_boxes(d, entry_start, stsd.end);
    let first_entry = entry_boxes
        .first()
        .ok_or_else(|| "stsd 缺少样本描述条目".to_string())?;
    let codec = first_entry.typ;
    let mut width = 0u16;
    let mut height = 0u16;
    let mut channel_count = 0u16;
    let mut sample_rate = 0u32;
    if handler == T_VIDE {
        if first_entry.pay_start + 28 <= first_entry.end {
            width = u16_be(d, first_entry.pay_start + 24);
            height = u16_be(d, first_entry.pay_start + 26);
        }
        if tkhd_width_fp == 0 && width > 0 {
            tkhd_width_fp = (width as u32) << 16;
        }
        if tkhd_height_fp == 0 && height > 0 {
            tkhd_height_fp = (height as u32) << 16;
        }
    } else if first_entry.pay_start + 28 <= first_entry.end {
        channel_count = u16_be(d, first_entry.pay_start + 16);
        sample_rate = u16_be(d, first_entry.pay_start + 24) as u32;
    }

    // stts
    let stts_box = find_box(d, stbl.pay_start, stbl.end, T_STTS)
        .ok_or_else(|| "轨道缺少 stts".to_string())?;
    let stts = parse_stts(d, stts_box)?;

    // ctts (optional)
    let ctts = match find_box(d, stbl.pay_start, stbl.end, T_CTTS) {
        Some(b) => Some(parse_ctts(d, b)?),
        None => None,
    };

    // stss (optional)
    let stss = match find_box(d, stbl.pay_start, stbl.end, T_STSS) {
        Some(b) => Some(parse_stss(d, b)?),
        None => None,
    };

    // stsz
    let stsz_box = find_box(d, stbl.pay_start, stbl.end, T_STSZ)
        .ok_or_else(|| "轨道缺少 stsz".to_string())?;
    let sample_sizes = parse_stsz(d, stsz_box)?;

    // stsc
    let stsc_box = find_box(d, stbl.pay_start, stbl.end, T_STSC)
        .ok_or_else(|| "轨道缺少 stsc".to_string())?;
    let stsc = parse_stsc(d, stsc_box)?;

    // stco / co64
    let chunk_offsets = if let Some(b) = find_box(d, stbl.pay_start, stbl.end, T_CO64) {
        parse_co64(d, b)?
    } else if let Some(b) = find_box(d, stbl.pay_start, stbl.end, T_STCO) {
        parse_stco(d, b)?
    } else {
        return Err("轨道缺少 stco/co64".into());
    };

    let chunks = build_source_chunks(file_len, &stsc, &chunk_offsets, &sample_sizes)?;

    Ok(Some(TrackMeta {
        handler,
        codec,
        width,
        height,
        channel_count,
        sample_rate,
        timescale,
        language,
        tkhd_flags,
        tkhd_volume,
        tkhd_matrix,
        tkhd_width_fp,
        tkhd_height_fp,
        hdlr_raw: d[hdlr.start..hdlr.end].to_vec(),
        media_hdr_raw,
        dinf_raw,
        stsd_raw: d[stsd.start..stsd.end].to_vec(),
        stts,
        ctts,
        stss,
        sample_sizes,
        chunks,
    }))
}

fn parse_stts(d: &[u8], b: BoxRef) -> Result<Vec<(u32, u32)>, String> {
    if b.pay_start + 8 > b.end {
        return Err("stts 长度异常".into());
    }
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 8 > b.end {
            return Err("stts 条目越界".into());
        }
        out.push((u32_be(d, p), u32_be(d, p + 4)));
        p += 8;
    }
    Ok(out)
}

fn parse_ctts(d: &[u8], b: BoxRef) -> Result<(u8, Vec<(u32, i32)>), String> {
    if b.pay_start + 8 > b.end {
        return Err("ctts 长度异常".into());
    }
    let ver = d[b.pay_start];
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 8 > b.end {
            return Err("ctts 条目越界".into());
        }
        let sc = u32_be(d, p);
        let off = i32_be(d, p + 4);
        out.push((sc, off));
        p += 8;
    }
    Ok((ver, out))
}

fn parse_stss(d: &[u8], b: BoxRef) -> Result<Vec<u32>, String> {
    if b.pay_start + 8 > b.end {
        return Err("stss 长度异常".into());
    }
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 4 > b.end {
            return Err("stss 条目越界".into());
        }
        out.push(u32_be(d, p));
        p += 4;
    }
    Ok(out)
}

fn parse_stsz(d: &[u8], b: BoxRef) -> Result<Vec<u32>, String> {
    if b.pay_start + 12 > b.end {
        return Err("stsz 长度异常".into());
    }
    let uniform = u32_be(d, b.pay_start + 4);
    let count = u32_be(d, b.pay_start + 8) as usize;
    if uniform != 0 {
        return Ok(vec![uniform; count]);
    }
    let mut out = Vec::with_capacity(count.min(262144));
    let mut p = b.pay_start + 12;
    for _ in 0..count {
        if p + 4 > b.end {
            return Err("stsz 条目越界".into());
        }
        out.push(u32_be(d, p));
        p += 4;
    }
    Ok(out)
}

fn parse_stsc(d: &[u8], b: BoxRef) -> Result<Vec<(u32, u32, u32)>, String> {
    if b.pay_start + 8 > b.end {
        return Err("stsc 长度异常".into());
    }
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 12 > b.end {
            return Err("stsc 条目越界".into());
        }
        out.push((u32_be(d, p), u32_be(d, p + 4), u32_be(d, p + 8)));
        p += 12;
    }
    Ok(out)
}

fn parse_stco(d: &[u8], b: BoxRef) -> Result<Vec<u64>, String> {
    if b.pay_start + 8 > b.end {
        return Err("stco 长度异常".into());
    }
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 4 > b.end {
            return Err("stco 条目越界".into());
        }
        out.push(u32_be(d, p) as u64);
        p += 4;
    }
    Ok(out)
}

fn parse_co64(d: &[u8], b: BoxRef) -> Result<Vec<u64>, String> {
    if b.pay_start + 8 > b.end {
        return Err("co64 长度异常".into());
    }
    let count = u32_be(d, b.pay_start + 4) as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    let mut p = b.pay_start + 8;
    for _ in 0..count {
        if p + 8 > b.end {
            return Err("co64 条目越界".into());
        }
        out.push(u64_be(d, p));
        p += 8;
    }
    Ok(out)
}

fn build_source_chunks(
    file_len: u64,
    stsc: &[(u32, u32, u32)],
    chunk_offsets: &[u64],
    sample_sizes: &[u32],
) -> Result<Vec<SourceChunk>, String> {
    if chunk_offsets.is_empty() && sample_sizes.is_empty() {
        return Ok(Vec::new());
    }
    if stsc.is_empty() {
        return Err("stsc 为空，无法映射 chunk".into());
    }
    let mut chunks = Vec::with_capacity(chunk_offsets.len());
    let mut sample_idx = 0usize;
    let mut stsc_idx = 0usize;

    for (ci, &offset) in chunk_offsets.iter().enumerate() {
        let chunk_no = (ci + 1) as u32;
        while stsc_idx + 1 < stsc.len() && stsc[stsc_idx + 1].0 <= chunk_no {
            stsc_idx += 1;
        }
        let (_, spc, sdi) = stsc[stsc_idx];
        let spc_usize = spc as usize;
        if sample_idx + spc_usize > sample_sizes.len() {
            return Err("MP4 stsc 与 stsz 样本数不匹配".into());
        }
        let mut byte_len = 0u64;
        for &sz in &sample_sizes[sample_idx..sample_idx + spc_usize] {
            byte_len += sz as u64;
        }
        if offset.saturating_add(byte_len) > file_len {
            return Err("MP4 chunk 数据偏移超出文件末尾，文件可能已损坏".into());
        }
        sample_idx += spc_usize;
        chunks.push(SourceChunk {
            file_offset: offset,
            byte_len,
            sample_count: spc,
            sample_desc_index: sdi,
        });
    }

    if sample_idx != sample_sizes.len() {
        return Err(format!(
            "MP4 样本索引不完整（解析 {} / 声明 {}）",
            sample_idx,
            sample_sizes.len()
        ));
    }
    Ok(chunks)
}

fn validate_compatibility(episodes: &[ParsedEpisode]) -> Result<(), String> {
    let base = &episodes[0].tracks;
    for (ep_idx, ep) in episodes.iter().enumerate().skip(1) {
        let ep_no = ep_idx + 1;
        if ep.tracks.len() != base.len() {
            return Err(format!(
                "第 {ep_no} 集轨道数量不一致（期望 {} 条，实际 {} 条），无法无损合并",
                base.len(),
                ep.tracks.len()
            ));
        }
        for (a, b) in base.iter().zip(ep.tracks.iter()) {
            if a.handler != b.handler {
                return Err(format!(
                    "第 {ep_no} 集轨道类型不一致（期望 {}，实际 {}），无法无损合并",
                    fourcc_str(a.handler),
                    fourcc_str(b.handler)
                ));
            }
            if a.codec != b.codec {
                return Err(format!(
                    "第 {ep_no} 集编码格式不一致（期望 {}，实际 {}），无法无损合并",
                    fourcc_str(a.codec),
                    fourcc_str(b.codec)
                ));
            }
            if a.timescale != b.timescale {
                return Err(format!(
                    "第 {ep_no} 集时间基准（timescale）不一致（期望 {}，实际 {}），无法无损合并",
                    a.timescale, b.timescale
                ));
            }
            if a.handler == T_VIDE {
                if a.width != b.width || a.height != b.height {
                    return Err(format!(
                        "第 {ep_no} 集视频分辨率不一致（期望 {}x{}，实际 {}x{}），无法无损合并",
                        a.width, a.height, b.width, b.height
                    ));
                }
            } else if a.handler == T_SOUN
                && (a.sample_rate != b.sample_rate || a.channel_count != b.channel_count)
            {
                return Err(format!(
                    "第 {ep_no} 集音频参数不一致（期望 {}Hz/{}声道，实际 {}Hz/{}声道），无法无损合并",
                    a.sample_rate, a.channel_count, b.sample_rate, b.channel_count
                ));
            }
        }
    }
    Ok(())
}

struct MergedTrack {
    base: TrackMeta,
    stts: Vec<(u32, u32)>,
    ctts: Option<(u8, Vec<(u32, i32)>)>,
    stss: Option<Vec<u32>>,
    sample_sizes: Vec<u32>,
    stsc: Vec<(u32, u32, u32)>,
    chunk_rel_offsets: Vec<u64>,
    duration: u64,
}

fn push_stts(out: &mut Vec<(u32, u32)>, count: u32, delta: u32) {
    if count == 0 {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.1 == delta {
            if let Some(sum) = last.0.checked_add(count) {
                last.0 = sum;
                return;
            }
        }
    }
    out.push((count, delta));
}

fn push_ctts(out: &mut Vec<(u32, i32)>, count: u32, offset: i32) {
    if count == 0 {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.1 == offset {
            if let Some(sum) = last.0.checked_add(count) {
                last.0 = sum;
                return;
            }
        }
    }
    out.push((count, offset));
}

/// 纯 Rust 无损拼接多个标准 MP4 文件为单个 `+faststart` MP4。
pub fn merge_mp4_files<F>(
    inputs: &[&Path],
    output: &Path,
    mut on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(MergeProgress),
{
    if inputs.len() < 2 {
        return Err("至少需要 2 个 MP4 文件才能合并".into());
    }

    let mut episodes = Vec::with_capacity(inputs.len());
    for (idx, p) in inputs.iter().enumerate() {
        episodes.push(parse_episode(p).map_err(|e| format!("解析第 {} 集失败: {e}", idx + 1))?);
    }
    validate_compatibility(&episodes)?;

    let track_count = episodes[0].tracks.len();
    let mut merged_tracks: Vec<MergedTrack> = Vec::with_capacity(track_count);
    let mut copy_plan: Vec<(usize, Vec<SourceChunk>)> = Vec::with_capacity(episodes.len());
    for idx in 0..episodes.len() {
        copy_plan.push((idx, Vec::new()));
    }

    // 预构建各轨样本表（先占位 chunk_rel_offsets，下面按集顺序排布 mdat）
    let mut track_has_ctts = vec![false; track_count];
    let mut track_ctts_v1 = vec![false; track_count];
    let mut track_has_stss = vec![false; track_count];
    for ep in &episodes {
        for (ti, tr) in ep.tracks.iter().enumerate() {
            if let Some((ver, ref entries)) = tr.ctts {
                track_has_ctts[ti] = true;
                if ver == 1 || entries.iter().any(|&(_, off)| off < 0) {
                    track_ctts_v1[ti] = true;
                }
            }
            if tr.stss.is_some() {
                track_has_stss[ti] = true;
            }
        }
    }

    for ti in 0..track_count {
        let mut stts = Vec::new();
        let mut ctts_entries = Vec::new();
        let mut stss_entries = Vec::new();
        let mut sample_sizes = Vec::new();
        let mut duration = 0u64;
        let mut sample_base = 0u32;

        for ep in &episodes {
            let tr = &ep.tracks[ti];
            for &(cnt, delta) in &tr.stts {
                push_stts(&mut stts, cnt, delta);
                duration = duration.saturating_add((cnt as u64) * (delta as u64));
            }
            if track_has_ctts[ti] {
                if let Some((_, ref entries)) = tr.ctts {
                    for &(cnt, off) in entries {
                        push_ctts(&mut ctts_entries, cnt, off);
                    }
                } else {
                    push_ctts(&mut ctts_entries, tr.sample_sizes.len() as u32, 0);
                }
            }
            if track_has_stss[ti] {
                if let Some(ref entries) = tr.stss {
                    for &s in entries {
                        stss_entries.push(sample_base.saturating_add(s));
                    }
                } else {
                    for s in 1..=(tr.sample_sizes.len() as u32) {
                        stss_entries.push(sample_base.saturating_add(s));
                    }
                }
            }
            sample_sizes.extend_from_slice(&tr.sample_sizes);
            sample_base = sample_base.saturating_add(tr.sample_sizes.len() as u32);
        }

        merged_tracks.push(MergedTrack {
            base: episodes[0].tracks[ti].clone(),
            stts,
            ctts: if track_has_ctts[ti] {
                Some((if track_ctts_v1[ti] { 1 } else { 0 }, ctts_entries))
            } else {
                None
            },
            stss: if track_has_stss[ti] {
                Some(stss_entries)
            } else {
                None
            },
            sample_sizes,
            stsc: Vec::new(),
            chunk_rel_offsets: Vec::new(),
            duration,
        });
    }

    // 按集顺序排布 mdat（每集内部按轨道原始文件偏移排序，保持读取局部性并利于流式播放）
    let mut mdat_payload_len = 0u64;
    let mut track_chunk_meta: Vec<Vec<(u32, u32)>> = vec![Vec::new(); track_count];
    for (ep_idx, ep) in episodes.iter().enumerate() {
        let mut ep_chunks: Vec<(usize, SourceChunk)> = Vec::new();
        for (ti, tr) in ep.tracks.iter().enumerate() {
            for &ch in &tr.chunks {
                ep_chunks.push((ti, ch));
            }
        }
        ep_chunks.sort_by_key(|&(_, ch)| ch.file_offset);
        for (ti, ch) in ep_chunks {
            merged_tracks[ti].chunk_rel_offsets.push(mdat_payload_len);
            track_chunk_meta[ti].push((ch.sample_count, ch.sample_desc_index));
            mdat_payload_len = mdat_payload_len.saturating_add(ch.byte_len);
            copy_plan[ep_idx].1.push(ch);
        }
    }

    // 压缩生成每轨 stsc
    for ti in 0..track_count {
        let mut stsc: Vec<(u32, u32, u32)> = Vec::new();
        let mut prev: Option<(u32, u32)> = None;
        for (ci, &(spc, sdi)) in track_chunk_meta[ti].iter().enumerate() {
            if prev != Some((spc, sdi)) {
                stsc.push(((ci + 1) as u32, spc, sdi));
                prev = Some((spc, sdi));
            }
        }
        merged_tracks[ti].stsc = stsc;
    }

    let ftyp_bytes = episodes[0]
        .ftyp_raw
        .clone()
        .unwrap_or_else(default_ftyp);

    let mdat_use_64 = mdat_payload_len.saturating_add(8) > u32::MAX as u64;
    let mdat_hdr_len = if mdat_use_64 { 16u64 } else { 8u64 };

    // 先估算一次 moov 大小以确定是否需要 co64
    let probe_moov = build_moov(&merged_tracks, 0, false);
    let est_max_offset = (ftyp_bytes.len() as u64)
        .saturating_add(probe_moov.len() as u64)
        .saturating_add(mdat_hdr_len)
        .saturating_add(mdat_payload_len);
    let use_co64 = est_max_offset > (u32::MAX as u64 - 16 * 1024 * 1024);

    let dummy_moov = if use_co64 {
        build_moov(&merged_tracks, 0, true)
    } else {
        probe_moov
    };
    let mdat_data_start = (ftyp_bytes.len() as u64)
        .saturating_add(dummy_moov.len() as u64)
        .saturating_add(mdat_hdr_len);
    let final_moov = build_moov(&merged_tracks, mdat_data_start, use_co64);
    if final_moov.len() != dummy_moov.len() {
        return Err("内部错误：moov 偏移表长度不一致".into());
    }

    let total_out_bytes = mdat_data_start.saturating_add(mdat_payload_len);
    let out_file = File::create(output).map_err(|e| format!("创建合并输出文件失败: {e}"))?;
    let mut writer = BufWriter::with_capacity(COPY_BUF_BYTES, out_file);

    writer
        .write_all(&ftyp_bytes)
        .map_err(|e| format!("写入 ftyp 失败: {e}"))?;
    writer
        .write_all(&final_moov)
        .map_err(|e| format!("写入 moov 失败: {e}"))?;
    if mdat_use_64 {
        writer
            .write_all(&1u32.to_be_bytes())
            .map_err(|e| format!("写入 mdat 头失败: {e}"))?;
        writer
            .write_all(b"mdat")
            .map_err(|e| format!("写入 mdat 头失败: {e}"))?;
        writer
            .write_all(&mdat_payload_len.saturating_add(16).to_be_bytes())
            .map_err(|e| format!("写入 mdat 64 位长度失败: {e}"))?;
    } else {
        writer
            .write_all(&((mdat_payload_len + 8) as u32).to_be_bytes())
            .map_err(|e| format!("写入 mdat 头失败: {e}"))?;
        writer
            .write_all(b"mdat")
            .map_err(|e| format!("写入 mdat 头失败: {e}"))?;
    }

    let mut bytes_written = mdat_data_start;
    let total_episodes = inputs.len();
    on_progress(MergeProgress {
        completed_episodes: 0,
        total_episodes,
        bytes_written,
        total_bytes: total_out_bytes,
    });

    let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
    for (ep_idx, chunks) in copy_plan {
        let mut src = File::open(inputs[ep_idx])
            .map_err(|e| format!("读取第 {} 集数据失败: {e}", ep_idx + 1))?;
        for ch in chunks {
            if ch.byte_len == 0 {
                continue;
            }
            src.seek(SeekFrom::Start(ch.file_offset))
                .map_err(|e| format!("定位第 {} 集数据块失败: {e}", ep_idx + 1))?;
            let mut rem = ch.byte_len;
            while rem > 0 {
                let want = (rem as usize).min(copy_buf.len());
                src.read_exact(&mut copy_buf[..want])
                    .map_err(|e| format!("读取第 {} 集媒体数据失败: {e}", ep_idx + 1))?;
                writer
                    .write_all(&copy_buf[..want])
                    .map_err(|e| format!("写入合并媒体数据失败: {e}"))?;
                rem -= want as u64;
                bytes_written += want as u64;
            }
        }
        on_progress(MergeProgress {
            completed_episodes: ep_idx + 1,
            total_episodes,
            bytes_written,
            total_bytes: total_out_bytes,
        });
    }

    writer
        .flush()
        .map_err(|e| format!("刷新合并文件缓冲失败: {e}"))?;
    Ok(total_out_bytes)
}

fn wrap_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
    out
}

fn default_ftyp() -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(b"isom");
    p.extend_from_slice(&512u32.to_be_bytes());
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    p.extend_from_slice(b"mp41");
    wrap_box(b"ftyp", &p)
}

fn default_vmhd() -> Vec<u8> {
    let mut p = vec![0u8; 12];
    p[3] = 1; // flags = 1
    wrap_box(b"vmhd", &p)
}

fn default_smhd() -> Vec<u8> {
    wrap_box(b"smhd", &[0u8; 8])
}

fn default_dinf() -> Vec<u8> {
    let url_box = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref = Vec::with_capacity(8 + url_box.len());
    dref.extend_from_slice(&0u32.to_be_bytes());
    dref.extend_from_slice(&1u32.to_be_bytes());
    dref.extend_from_slice(&url_box);
    wrap_box(b"dinf", &wrap_box(b"dref", &dref))
}

fn build_mvhd(timescale: u32, duration: u64, next_track_id: u32) -> Vec<u8> {
    let use_v1 = duration > u32::MAX as u64;
    let mut p = Vec::with_capacity(112);
    if use_v1 {
        p.extend_from_slice(&[1, 0, 0, 0]);
        p.extend_from_slice(&0u64.to_be_bytes()); // creation
        p.extend_from_slice(&0u64.to_be_bytes()); // modification
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
    } else {
        p.extend_from_slice(&[0, 0, 0, 0]);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    p.extend_from_slice(&0x00010000u32.to_be_bytes()); // rate 1.0
    p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    p.extend_from_slice(&[0u8; 10]); // reserved
    // unity matrix
    p.extend_from_slice(&[
        0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0x40, 0, 0, 0,
    ]);
    p.extend_from_slice(&[0u8; 24]); // pre_defined
    p.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_box(b"mvhd", &p)
}

fn build_tkhd(track_id: u32, duration: u64, base: &TrackMeta) -> Vec<u8> {
    let use_v1 = duration > u32::MAX as u64;
    let mut p = Vec::with_capacity(96);
    let flags = base.tkhd_flags & 0x00ff_ffff;
    if use_v1 {
        p.push(1);
        p.push(((flags >> 16) & 0xff) as u8);
        p.push(((flags >> 8) & 0xff) as u8);
        p.push((flags & 0xff) as u8);
        p.extend_from_slice(&0u64.to_be_bytes());
        p.extend_from_slice(&0u64.to_be_bytes());
        p.extend_from_slice(&track_id.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
    } else {
        p.push(0);
        p.push(((flags >> 16) & 0xff) as u8);
        p.push(((flags >> 8) & 0xff) as u8);
        p.push((flags & 0xff) as u8);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&track_id.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&0u16.to_be_bytes()); // layer
    p.extend_from_slice(&0u16.to_be_bytes()); // alt_group
    p.extend_from_slice(&base.tkhd_volume.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    p.extend_from_slice(&base.tkhd_matrix);
    p.extend_from_slice(&base.tkhd_width_fp.to_be_bytes());
    p.extend_from_slice(&base.tkhd_height_fp.to_be_bytes());
    wrap_box(b"tkhd", &p)
}

fn build_mdhd(timescale: u32, duration: u64, language: u16) -> Vec<u8> {
    let use_v1 = duration > u32::MAX as u64;
    let mut p = Vec::with_capacity(36);
    if use_v1 {
        p.extend_from_slice(&[1, 0, 0, 0]);
        p.extend_from_slice(&0u64.to_be_bytes());
        p.extend_from_slice(&0u64.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
    } else {
        p.extend_from_slice(&[0, 0, 0, 0]);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    p.extend_from_slice(&language.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    wrap_box(b"mdhd", &p)
}

fn build_stts(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + entries.len() * 8);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(cnt, delta) in entries {
        p.extend_from_slice(&cnt.to_be_bytes());
        p.extend_from_slice(&delta.to_be_bytes());
    }
    wrap_box(b"stts", &p)
}

fn build_ctts(ver: u8, entries: &[(u32, i32)]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + entries.len() * 8);
    p.extend_from_slice(&[ver, 0, 0, 0]);
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(cnt, off) in entries {
        p.extend_from_slice(&cnt.to_be_bytes());
        p.extend_from_slice(&off.to_be_bytes());
    }
    wrap_box(b"ctts", &p)
}

fn build_stss(entries: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + entries.len() * 4);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &s in entries {
        p.extend_from_slice(&s.to_be_bytes());
    }
    wrap_box(b"stss", &p)
}

fn build_stsz(sizes: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + sizes.len() * 4);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes()); // per-sample sizes
    p.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        p.extend_from_slice(&sz.to_be_bytes());
    }
    wrap_box(b"stsz", &p)
}

fn build_stsc(entries: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + entries.len() * 12);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(fc, spc, sdi) in entries {
        p.extend_from_slice(&fc.to_be_bytes());
        p.extend_from_slice(&spc.to_be_bytes());
        p.extend_from_slice(&sdi.to_be_bytes());
    }
    wrap_box(b"stsc", &p)
}

fn build_chunk_offsets(rel_offsets: &[u64], mdat_data_start: u64, use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut p = Vec::with_capacity(8 + rel_offsets.len() * 8);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
        for &rel in rel_offsets {
            p.extend_from_slice(&mdat_data_start.saturating_add(rel).to_be_bytes());
        }
        wrap_box(b"co64", &p)
    } else {
        let mut p = Vec::with_capacity(8 + rel_offsets.len() * 4);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
        for &rel in rel_offsets {
            p.extend_from_slice(&(mdat_data_start.saturating_add(rel) as u32).to_be_bytes());
        }
        wrap_box(b"stco", &p)
    }
}

fn build_moov(tracks: &[MergedTrack], mdat_data_start: u64, use_co64: bool) -> Vec<u8> {
    let mvhd_timescale = 1000u32;
    let mut movie_duration_ms = 0u64;
    let mut trak_durations_ms = Vec::with_capacity(tracks.len());
    for tr in tracks {
        let dur_ms = ((tr.duration as u128) * (mvhd_timescale as u128)
            / (tr.base.timescale.max(1) as u128)) as u64;
        movie_duration_ms = movie_duration_ms.max(dur_ms);
        trak_durations_ms.push(dur_ms);
    }

    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&build_mvhd(
        mvhd_timescale,
        movie_duration_ms,
        (tracks.len() as u32) + 1,
    ));

    for (idx, tr) in tracks.iter().enumerate() {
        let track_id = (idx + 1) as u32;
        let mut stbl_payload = Vec::new();
        stbl_payload.extend_from_slice(&tr.base.stsd_raw);
        stbl_payload.extend_from_slice(&build_stts(&tr.stts));
        if let Some((ver, ref entries)) = tr.ctts {
            stbl_payload.extend_from_slice(&build_ctts(ver, entries));
        }
        if let Some(ref entries) = tr.stss {
            stbl_payload.extend_from_slice(&build_stss(entries));
        }
        stbl_payload.extend_from_slice(&build_stsc(&tr.stsc));
        stbl_payload.extend_from_slice(&build_stsz(&tr.sample_sizes));
        stbl_payload.extend_from_slice(&build_chunk_offsets(
            &tr.chunk_rel_offsets,
            mdat_data_start,
            use_co64,
        ));
        let stbl = wrap_box(b"stbl", &stbl_payload);

        let mut minf_payload = Vec::new();
        minf_payload.extend_from_slice(&tr.base.media_hdr_raw);
        minf_payload.extend_from_slice(&tr.base.dinf_raw);
        minf_payload.extend_from_slice(&stbl);
        let minf = wrap_box(b"minf", &minf_payload);

        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&build_mdhd(
            tr.base.timescale,
            tr.duration,
            tr.base.language,
        ));
        mdia_payload.extend_from_slice(&tr.base.hdlr_raw);
        mdia_payload.extend_from_slice(&minf);
        let mdia = wrap_box(b"mdia", &mdia_payload);

        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&build_tkhd(track_id, trak_durations_ms[idx], &tr.base));
        trak_payload.extend_from_slice(&mdia);
        moov_payload.extend_from_slice(&wrap_box(b"trak", &trak_payload));
    }

    wrap_box(b"moov", &moov_payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn has_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn native_mp4_merge_and_mismatch_validation() {
        let external_dir = std::env::var("LVGUO_TEST_MP4_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from);
        let dir = if let Some(ref ext) = external_dir {
            ext.clone()
        } else {
            if !has_ffmpeg() {
                return;
            }
            let d = std::env::temp_dir().join(format!("lvguo_mp4_merge_test_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        };

        let ep1 = dir.join("ep1.mp4");
        let ep2 = dir.join("ep2.mp4");
        let ep_bad = dir.join("ep_bad.mp4");
        let merged = dir.join("merged.mp4");

        if external_dir.is_none() {
            // 生成两集相同参数的 H.264 (含 B 帧 ctts) + AAC 标准 MP4
            for (p, freq) in [(&ep1, "440"), (&ep2, "660")] {
                let st = Command::new("ffmpeg")
                    .args([
                        "-y", "-v", "error",
                        "-f", "lavfi", "-i", "testsrc=duration=1.2:size=320x240:rate=25",
                        "-f", "lavfi", "-i", &format!("sine=frequency={freq}:sample_rate=44100:duration=1.2"),
                        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-bf", "2",
                        "-c:a", "aac", "-ac", "2", "-ar", "44100",
                        "-movflags", "+faststart",
                    ])
                    .arg(p)
                    .status()
                    .unwrap();
                assert!(st.success(), "ffmpeg failed to create fixture");
            }

            // 生成分辨率不一致的分集，验证前置校验能明确拒绝
            let st_bad = Command::new("ffmpeg")
                .args([
                    "-y", "-v", "error",
                    "-f", "lavfi", "-i", "testsrc=duration=1.0:size=160x120:rate=25",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=1.0",
                    "-c:v", "libx264", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-ac", "2", "-ar", "44100",
                ])
                .arg(&ep_bad)
                .status()
                .unwrap();
            assert!(st_bad.success());
        }

        // 1. 正常合并
        let mut progress_steps = Vec::new();
        let bytes = merge_mp4_files(&[ep1.as_path(), ep2.as_path()], &merged, |p| {
            progress_steps.push((p.completed_episodes, p.total_episodes));
        })
        .expect("native merge should succeed");
        assert!(bytes > 1000);
        assert_eq!(progress_steps.last(), Some(&(2, 2)));

        // 验证 +faststart：ftyp 后紧跟 moov（moov 在 mdat 之前）
        let raw = std::fs::read(&merged).unwrap();
        let top = parse_boxes(&raw, 0, raw.len());
        let moov_pos = top.iter().position(|b| b.typ == T_MOOV).unwrap();
        let mdat_pos = top.iter().position(|b| b.typ == tag(b"mdat")).unwrap();
        assert!(moov_pos < mdat_pos, "expected +faststart moov before mdat");

        // 用 ffmpeg 完整解码校验合并后的 MP4 无任何错误
        if has_ffmpeg() {
            let verify = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&merged)
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            assert!(
                verify.status.success() && verify.stderr.is_empty(),
                "ffmpeg decode check failed: {}",
                String::from_utf8_lossy(&verify.stderr)
            );
        }

        // 2. 分辨率不一致应被拒绝
        let err = merge_mp4_files(&[ep1.as_path(), ep_bad.as_path()], &dir.join("bad.mp4"), |_| {})
            .unwrap_err();
        assert!(err.contains("分辨率不一致"), "unexpected err: {err}");

        if external_dir.is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
