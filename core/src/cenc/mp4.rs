use aes::cipher::{KeyIvInit, StreamCipher};
use aes::Aes128;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

#[inline]
fn u32_be(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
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

#[inline]
const fn tag(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const T_MOOV: u32 = tag(b"moov");
const T_TRAK: u32 = tag(b"trak");
const T_MDIA: u32 = tag(b"mdia");
const T_MINF: u32 = tag(b"minf");
const T_STBL: u32 = tag(b"stbl");
const T_STSD: u32 = tag(b"stsd");
const T_STSZ: u32 = tag(b"stsz");
const T_STCO: u32 = tag(b"stco");
const T_CO64: u32 = tag(b"co64");
const T_STSC: u32 = tag(b"stsc");
const T_SENC: u32 = tag(b"senc");
const T_SAIZ: u32 = tag(b"saiz");
const T_SAIO: u32 = tag(b"saio");
const T_SGPD: u32 = tag(b"sgpd");
const T_SBGP: u32 = tag(b"sbgp");
const T_SINF: u32 = tag(b"sinf");
const T_FRMA: u32 = tag(b"frma");
const T_HVCC: u32 = tag(b"hvcC");
const T_FREE: u32 = tag(b"free");
const T_MP4A: u32 = tag(b"mp4a");

fn is_visual(t: u32) -> bool {
    matches!(
        &t.to_be_bytes(),
        b"encv" | b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"bvc2" | b"av01" | b"dvh1"
    )
}

fn is_audio(t: u32) -> bool {
    matches!(&t.to_be_bytes(), b"enca" | b"mp4a" | b"ac-3" | b"ec-3")
}

#[derive(Clone, Copy)]
struct BoxRef {
    start: usize,
    pay_start: usize,
    end: usize,
    typ: u32,
}

fn boxes(d: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut i = start;
    while i + 8 <= end {
        let mut size = u32_be(d, i) as usize;
        let mut hdr = 8usize;
        if size == 1 {
            if i + 16 > end {
                break;
            }
            let s64 = u64_be(d, i + 8);
            if s64 > (end - i) as u64 {
                break;
            }
            size = s64 as usize;
            hdr = 16;
        } else if size == 0 {
            size = end - i;
        }
        if size < hdr || i + size > end {
            break;
        }
        out.push(BoxRef {
            start: i,
            pay_start: i + hdr,
            end: i + size,
            typ: u32_be(d, i + 4),
        });
        i += size;
    }
    out
}

fn find_box(d: &[u8], start: usize, end: usize, t: u32) -> Option<BoxRef> {
    boxes(d, start, end).into_iter().find(|b| b.typ == t)
}

/// 按 ITU-T H.265 Table A.8 计算在给定编码等级 `MaxLumaPs` 下，
/// 当前画面像素数 `luma_ps` 所允许的最大解码图像缓冲区大小 `MaxDpbSize`。
fn hevc_max_dpb_size(max_luma_ps: u64, luma_ps: u64) -> u64 {
    const MAX_DPB_PIC_BUF: u64 = 6;
    if luma_ps <= max_luma_ps / 4 {
        (4 * MAX_DPB_PIC_BUF).min(16)
    } else if luma_ps <= max_luma_ps / 2 {
        (2 * MAX_DPB_PIC_BUF).min(16)
    } else if luma_ps <= (3 * max_luma_ps) / 4 {
        ((4 * MAX_DPB_PIC_BUF) / 3).min(16)
    } else {
        MAX_DPB_PIC_BUF
    }
}

/// 上游不少片源把 HEVC 的 general_level_idc 写成 186（Level 6.2），
/// 与 540P/1080P 的实际画面完全不符。按等级过滤解码能力的播放器
/// （Android Media3 等）会判定 NO_EXCEEDS_CAPABILITIES 而拒绝起播，
/// 因此同时按分辨率、帧率与 VPS 声明的 DPB 需求帧数重算可信等级，
/// 防止 1080p 因 MaxDpbSize 不足被降成 Level 4.1（仅允许 6 帧 DPB）而硬件解码卡顿。
fn hevc_level_idc_for(width: u64, height: u64, required_dpb: u64) -> u8 {
    // (level_idc, MaxLumaPs, MaxLumaSr)；按 60fps 估算，宁高不低。
    const LEVELS: &[(u8, u64, u64)] = &[
        (30, 36_864, 552_960),
        (60, 122_880, 3_686_400),
        (63, 245_760, 7_372_800),
        (90, 552_960, 16_588_800),
        (93, 983_040, 33_177_600),
        (120, 2_228_224, 66_846_720),
        (123, 2_228_224, 133_693_440),
        (150, 8_912_896, 267_386_880),
        (153, 8_912_896, 534_773_760),
        (156, 8_912_896, 1_069_547_520),
        (180, 35_651_584, 1_069_547_520),
        (183, 35_651_584, 2_139_095_040),
        (186, 35_651_584, 4_278_190_080),
    ];
    let luma_ps = width.saturating_mul(height);
    let luma_sr = luma_ps.saturating_mul(60);
    for &(idc, max_ps, max_sr) in LEVELS {
        if luma_ps <= max_ps
            && luma_sr <= max_sr
            && hevc_max_dpb_size(max_ps, luma_ps) >= required_dpb
        {
            return idc;
        }
    }
    186
}

struct RbspBits<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> RbspBits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.bytes.len() {
            return None;
        }
        let bit_shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some((self.bytes[byte_idx] >> bit_shift) & 1)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | (self.read_bit()? as u32);
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        if self.bit_pos.checked_add(n)? > self.bytes.len() * 8 {
            return None;
        }
        self.bit_pos += n;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u64> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)? as u64;
        Some(((1u64 << zeros) - 1) + suffix)
    }
}

/// 解析 HEVC VPS NAL 单元中声明的最大 DPB 缓冲帧数（`vps_max_dec_pic_buffering_minus1 + 1`）。
fn parse_vps_max_dpb(nal: &[u8]) -> Option<u64> {
    if nal.len() <= 2 {
        return None;
    }
    let mut rbsp = Vec::with_capacity(nal.len() - 2);
    let mut zeros = 0usize;
    for &b in &nal[2..] {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }

    let mut r = RbspBits::new(&rbsp);
    // vps_video_parameter_set_id(4) + internal(1) + available(1) + max_layers_minus1(6)
    r.skip_bits(12)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    // temporal_id_nesting_flag(1) + reserved_0xffff_16bits(16)
    r.skip_bits(17)?;

    // profile_tier_level(1, max_sub_layers_minus1)
    r.skip_bits(96)?;
    let mut sub_layer_flags = [(false, false); 7];
    for flag in sub_layer_flags.iter_mut().take(max_sub_layers_minus1) {
        let p = r.read_bit()? != 0;
        let l = r.read_bit()? != 0;
        *flag = (p, l);
    }
    if max_sub_layers_minus1 > 0 {
        r.skip_bits((8 - max_sub_layers_minus1) * 2)?;
    }
    for &(p, l) in sub_layer_flags.iter().take(max_sub_layers_minus1) {
        if p {
            r.skip_bits(88)?;
        }
        if l {
            r.skip_bits(8)?;
        }
    }

    let ordering_present = r.read_bit()? != 0;
    let start = if ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    let mut max_dpb = 1u64;
    for _ in start..=max_sub_layers_minus1 {
        let dpb_m1 = r.read_ue()?;
        let _reorder = r.read_ue()?;
        let _latency = r.read_ue()?;
        max_dpb = max_dpb.max(dpb_m1.saturating_add(1));
    }
    Some(max_dpb.clamp(1, 16))
}

/// 从 `hvcC` 的 VPS 参数集读取实际需要的 DPB 帧数；若缺省或无法解析，保守按 8 帧处理。
fn hvcc_required_dpb(d: &[u8], hvcc: BoxRef) -> u64 {
    let p = hvcc.pay_start;
    if p + 23 > hvcc.end {
        return 8;
    }
    let arrays = d[p + 22] as usize;
    let mut at = p + 23;
    for _ in 0..arrays {
        if at + 3 > hvcc.end {
            break;
        }
        let nal_type = d[at] & 0x3f;
        let count = u16::from_be_bytes([d[at + 1], d[at + 2]]) as usize;
        at += 3;
        for _ in 0..count {
            if at + 2 > hvcc.end {
                return 8;
            }
            let len = u16::from_be_bytes([d[at], d[at + 1]]) as usize;
            at += 2;
            if at + len > hvcc.end {
                return 8;
            }
            if nal_type == 32 {
                if let Some(dpb) = parse_vps_max_dpb(&d[at..at + len]) {
                    return dpb;
                }
            }
            at += len;
        }
    }
    8
}

/// hvcC 内嵌参数集的 general_level_idc（相对 NAL 头之后的 RBSP 偏移）：
/// VPS 为 2 字节层信息 + 2 字节 0xFFFF 保留 + profile_tier_level，等级在第 15 字节；
/// SPS 为 1 字节层信息 + profile_tier_level，等级在第 12 字节。
/// 扫描时需跳过防竞争字节 0x000003。VPS 与 SPS 的 profile_tier_level 必须一致，
/// 只改 SPS 会让严格校验的解码器在 configure 阶段直接拒绝初始化。
/// 对单个 HEVC NAL 单元原地修正 RBSP `general_level_idc`（逐字节状态机跳过 0x000003）。
/// 目标等级均 >= 30，替换单字节既不会触发防竞争转义也不会改变 NAL/Sample 长度。
fn patch_nal_rbsp_level(nal: &mut [u8], target: usize, level: u8) {
    if nal.len() <= 2 {
        return;
    }
    let mut rbsp = 0usize;
    let mut zeros = 0usize;
    for b in &mut nal[2..] {
        if zeros == 2 && *b == 3 {
            zeros = 0;
            continue;
        }
        if rbsp == target {
            *b = level;
            return;
        }
        zeros = if *b == 0 { zeros + 1 } else { 0 };
        rbsp += 1;
    }
}

/// 扫描解密后的 HEVC 样本头部，原地同步修正带内（in-band）VPS/SPS 参数集等级，
/// 确保 `moov/hvcC` 与 `mdat` 码流内参数集等级在所有平台上完全一致。
fn patch_inband_hevc_sample(sample: &mut [u8], nal_len_size: usize, level: u8) {
    if !(1..=4).contains(&nal_len_size) {
        return;
    }
    let mut pos = 0usize;
    while pos + nal_len_size <= sample.len() {
        let mut nal_len = 0usize;
        for &b in &sample[pos..pos + nal_len_size] {
            nal_len = (nal_len << 8) | (b as usize);
        }
        let nal_start = pos + nal_len_size;
        if nal_len == 0 || nal_len > sample.len() - nal_start {
            break;
        }
        let nal_end = nal_start + nal_len;
        if nal_len > 2 {
            let nal_type = (sample[nal_start] >> 1) & 0x3F;
            if nal_type < 32 {
                // 参数集始终位于 VCL 图像切片 NAL 之前；遇到首条视频切片即可停止扫描。
                break;
            }
            match nal_type {
                32 => patch_nal_rbsp_level(&mut sample[nal_start..nal_end], 15, level),
                33 => patch_nal_rbsp_level(&mut sample[nal_start..nal_end], 12, level),
                _ => {}
            }
        }
        pos = nal_end;
    }
}

fn patch_parameter_set_level(d: &mut [u8], hvcc: BoxRef, level: u8) {
    let p = hvcc.pay_start;
    if p + 23 > hvcc.end {
        return;
    }
    let arrays = d[p + 22] as usize;
    let mut at = p + 23;
    for _ in 0..arrays {
        if at + 3 > hvcc.end {
            return;
        }
        let target = match d[at] & 0x3f {
            32 => Some(15usize),
            33 => Some(12usize),
            _ => None,
        };
        let count = u16::from_be_bytes([d[at + 1], d[at + 2]]) as usize;
        at += 3;
        for _ in 0..count {
            if at + 2 > hvcc.end {
                return;
            }
            let len = u16::from_be_bytes([d[at], d[at + 1]]) as usize;
            at += 2;
            if at + len > hvcc.end {
                return;
            }
            if let Some(target) = target {
                patch_nal_rbsp_level(&mut d[at..at + len], target, level);
            }
            at += len;
        }
    }
}

fn patch_hevc_level(d: &mut [u8]) -> Option<(usize, u8)> {
    let top = find_box(d, 0, d.len(), T_MOOV)?;
    let mut patched: Option<(usize, u8)> = None;
    for trak in boxes(d, top.pay_start, top.end) {
        if trak.typ != T_TRAK {
            continue;
        }
        let Some(mdia) = find_box(d, trak.pay_start, trak.end, T_MDIA) else {
            continue;
        };
        let Some(minf) = find_box(d, mdia.pay_start, mdia.end, T_MINF) else {
            continue;
        };
        let Some(stbl) = find_box(d, minf.pay_start, minf.end, T_STBL) else {
            continue;
        };
        let Some(stsd) = find_box(d, stbl.pay_start, stbl.end, T_STSD) else {
            continue;
        };
        for entry in boxes(d, stsd.pay_start.saturating_add(8), stsd.end) {
            // VisualSampleEntry 固定 78 字节（8 字节 SampleEntry + 70 字节扩展），
            // 之后才是 hvcC 等子盒子；宽高在 payload +24/+26。
            if !is_visual(entry.typ) || entry.pay_start + 78 > entry.end {
                continue;
            }
            let width =
                u16::from_be_bytes([d[entry.pay_start + 24], d[entry.pay_start + 25]]) as u64;
            let height =
                u16::from_be_bytes([d[entry.pay_start + 26], d[entry.pay_start + 27]]) as u64;
            if width == 0 || height == 0 {
                continue;
            }
            let Some(hvcc) = find_box(d, entry.pay_start + 78, entry.end, T_HVCC) else {
                continue;
            };
            if hvcc.pay_start + 23 > hvcc.end {
                continue;
            }
            let declared = d[hvcc.pay_start + 12];
            let required_dpb = hvcc_required_dpb(d, hvcc);
            let target = hevc_level_idc_for(width, height, required_dpb);
            if declared <= target {
                continue;
            }
            d[hvcc.pay_start + 12] = target;
            patch_parameter_set_level(d, hvcc, target);
            let nal_len_size = ((d[hvcc.pay_start + 21] & 0x03) as usize) + 1;
            patched = Some((nal_len_size, target));
        }
    }
    patched
}

struct Trak {
    sizes: Vec<usize>,
    chunks: Vec<i64>,
    stsc: Vec<[usize; 3]>,
    ivs: Vec<Vec<u8>>,
    subs: Vec<Vec<usize>>,
    stbl: BoxRef,
    has_hvcc: bool,
}

impl Trak {
    fn sample_offsets(&self) -> Vec<i64> {
        let mut offs = Vec::new();
        let mut si = 0usize;
        for (ci, &chunk_off) in self.chunks.iter().enumerate() {
            let mut spc: isize = -1;
            for e in &self.stsc {
                if ci + 1 >= e[0] {
                    spc = e[1] as isize;
                }
            }
            if spc < 0 {
                break;
            }
            let mut off = chunk_off;
            for _ in 0..(spc as usize) {
                if si >= self.sizes.len() {
                    break;
                }
                offs.push(off);
                off += self.sizes[si] as i64;
                si += 1;
            }
        }
        offs
    }
}

fn parse_trak(d: &[u8], tr: BoxRef) -> Option<Trak> {
    let mdia = find_box(d, tr.pay_start, tr.end, T_MDIA)?;
    let minf = find_box(d, mdia.pay_start, mdia.end, T_MINF)?;
    let stbl = find_box(d, minf.pay_start, minf.end, T_STBL)?;
    let has_hvcc = find_box(d, stbl.pay_start, stbl.end, T_STSD)
        .map(|stsd| {
            boxes(d, stsd.pay_start.saturating_add(8), stsd.end).into_iter().any(|e| {
                is_visual(e.typ)
                    && e.pay_start + 78 <= e.end
                    && find_box(d, e.pay_start + 78, e.end, T_HVCC).is_some()
            })
        })
        .unwrap_or(false);
    let stsz = find_box(d, stbl.pay_start, stbl.end, T_STSZ)?;
    if stsz.pay_start + 12 > stsz.end {
        return None;
    }
    let fixed = u32_be(d, stsz.pay_start + 4) as usize;
    let n = u32_be(d, stsz.pay_start + 8) as usize;
    let mut sizes = Vec::with_capacity(n);
    for i in 0..n {
        if fixed > 0 {
            sizes.push(fixed);
        } else {
            let off = stsz.pay_start + 12 + i * 4;
            if off + 4 > stsz.end {
                return None;
            }
            sizes.push(u32_be(d, off) as usize);
        }
    }

    let (stco, co64) = match find_box(d, stbl.pay_start, stbl.end, T_STCO) {
        Some(b) => (b, false),
        None => (find_box(d, stbl.pay_start, stbl.end, T_CO64)?, true),
    };
    if stco.pay_start + 8 > stco.end {
        return None;
    }
    let nc = u32_be(d, stco.pay_start + 4) as usize;
    let mut chunks = Vec::with_capacity(nc);
    for i in 0..nc {
        if co64 {
            let off = stco.pay_start + 8 + i * 8;
            if off + 8 > stco.end {
                return None;
            }
            chunks.push(u64_be(d, off) as i64);
        } else {
            let off = stco.pay_start + 8 + i * 4;
            if off + 4 > stco.end {
                return None;
            }
            chunks.push(u32_be(d, off) as i64);
        }
    }

    let stsc_box = find_box(d, stbl.pay_start, stbl.end, T_STSC)?;
    if stsc_box.pay_start + 8 > stsc_box.end {
        return None;
    }
    let ne = u32_be(d, stsc_box.pay_start + 4) as usize;
    let mut stsc = Vec::with_capacity(ne);
    for i in 0..ne {
        let o = stsc_box.pay_start + 8 + i * 12;
        if o + 12 > stsc_box.end {
            return None;
        }
        stsc.push([
            u32_be(d, o) as usize,
            u32_be(d, o + 4) as usize,
            u32_be(d, o + 8) as usize,
        ]);
    }

    let mut ivs = Vec::new();
    let mut subs = Vec::new();
    if let Some(senc) = find_box(d, stbl.pay_start, stbl.end, T_SENC) {
        if senc.pay_start + 8 <= senc.end {
            let vf = u32_be(d, senc.pay_start);
            let mut iv_size = (vf & 0xFF) as usize;
            if iv_size == 0 {
                iv_size = 8;
            }
            let cnt = u32_be(d, senc.pay_start + 4) as usize;
            let mut off = senc.pay_start + 8;
            for _ in 0..cnt {
                if off + iv_size > senc.end {
                    return None;
                }
                ivs.push(d[off..off + iv_size].to_vec());
                off += iv_size;
                if (vf & 2) != 0 {
                    if off + 2 > senc.end {
                        return None;
                    }
                    let sn = u16::from_be_bytes([d[off], d[off + 1]]) as usize;
                    off += 2;
                    let mut lst = Vec::with_capacity(sn * 2);
                    for _ in 0..sn {
                        if off + 6 > senc.end {
                            return None;
                        }
                        lst.push(u16::from_be_bytes([d[off], d[off + 1]]) as usize);
                        lst.push(u32_be(d, off + 2) as usize);
                        off += 6;
                    }
                    subs.push(lst);
                } else {
                    subs.push(Vec::new());
                }
            }
        }
    }

    Some(Trak {
        sizes,
        chunks,
        stsc,
        ivs,
        subs,
        stbl,
        has_hvcc,
    })
}

fn set_type(d: &mut [u8], at: usize, t: u32) {
    d[at + 4..at + 8].copy_from_slice(&t.to_be_bytes());
}

fn find_deep_sinf(d: &[u8], e: BoxRef) -> Option<BoxRef> {
    let limit = (e.pay_start + 140).min(e.end.saturating_sub(8));
    for o in e.pay_start..limit {
        let sz = u32_be(d, o) as usize;
        if sz < 8 || sz > e.end - o {
            continue;
        }
        let ok_tag = (4..8).all(|k| d[o + k] >= 32 && d[o + k] < 127);
        if !ok_tag {
            continue;
        }
        for b in boxes(d, o, e.end) {
            if b.typ == T_SINF {
                return Some(b);
            }
        }
        return None;
    }
    None
}

fn patch_stbl(d: &mut [u8], stbl: BoxRef) {
    let children = boxes(d, stbl.pay_start, stbl.end);
    for b in children {
        match b.typ {
            T_SENC | T_SAIZ | T_SAIO | T_SGPD | T_SBGP => set_type(d, b.start, T_FREE),
            T_STSD => {
                let entries = boxes(d, b.pay_start + 8, b.end);
                for e in entries {
                    let mut real = 0u32;
                    if is_visual(e.typ) {
                        if let Some(sinf) = find_deep_sinf(d, e) {
                            if let Some(frma) = find_box(d, sinf.pay_start, sinf.end, T_FRMA) {
                                real = u32_be(d, frma.pay_start);
                            }
                            set_type(d, sinf.start, T_FREE);
                        }
                    } else if is_audio(e.typ) {
                        if let Some(sinf) = find_deep_sinf(d, e) {
                            real = T_MP4A;
                            set_type(d, sinf.start, T_FREE);
                        }
                    }
                    if real != 0 {
                        set_type(d, e.start, real);
                    }
                }
            }
            _ => {}
        }
    }
}

use crate::config::HevcLevelPatchMode;
use std::sync::atomic::{AtomicBool, Ordering};

static DEFAULT_PATCH_HEVC_LEVEL: AtomicBool = AtomicBool::new(true);

/// 设置全局默认的 HEVC 等级修正开关（由 CoreInitConfig.options.hevcLevelPatch 初始化）。
pub fn set_hevc_level_patch_mode(mode: HevcLevelPatchMode) {
    DEFAULT_PATCH_HEVC_LEVEL.store(mode.should_patch(), Ordering::Relaxed);
}

pub fn hevc_level_patch_enabled() -> bool {
    DEFAULT_PATCH_HEVC_LEVEL.load(Ordering::Relaxed)
}

pub fn decrypt_mp4(data: &mut [u8], key: &[u8; 16]) -> Result<(), String> {
    decrypt_mp4_with_options(data, key, hevc_level_patch_enabled())
}

pub fn decrypt_mp4_with_options(
    data: &mut [u8],
    key: &[u8; 16],
    patch_hevc: bool,
) -> Result<(), String> {
    let moov = boxes(data, 0, data.len())
        .into_iter()
        .find(|b| b.typ == T_MOOV)
        .ok_or_else(|| "缺少视频索引".to_string())?;

    let mut traks = Vec::new();
    for b in boxes(data, moov.pay_start, moov.end) {
        if b.typ == T_TRAK {
            if let Some(t) = parse_trak(data, b) {
                traks.push(t);
            }
        }
    }
    if traks.is_empty() {
        return Err("视频索引不完整".to_string());
    }

    for t in &traks {
        if t.ivs.is_empty() {
            continue;
        }
        let offs = t.sample_offsets();
        let n = offs.len().min(t.ivs.len()).min(t.sizes.len());
        for k in 0..n {
            let off = offs[k];
            let size = t.sizes[k];
            if off < 0 || (off as usize) + size > data.len() {
                return Err("视频样本越界".to_string());
            }
            let off = off as usize;
            let mut iv = [0u8; 16];
            let iv_src = &t.ivs[k];
            let copy_len = iv_src.len().min(8);
            iv[..copy_len].copy_from_slice(&iv_src[..copy_len]);

            let sub = t.subs.get(k).filter(|s| !s.is_empty());
            if sub.is_none() {
                let mut cipher = Aes128Ctr::new(key.into(), &iv.into());
                cipher.apply_keystream(&mut data[off..off + size]);
                continue;
            }
            let sub = sub.unwrap();
            let mut ks = vec![0u8; size];
            let mut cipher = Aes128Ctr::new(key.into(), &iv.into());
            cipher.apply_keystream(&mut ks);
            let mut pos = 0usize;
            let mut i = 0usize;
            while i + 1 < sub.len() {
                pos += sub[i];
                let enc_len = sub[i + 1];
                if pos + enc_len > size {
                    return Err("视频子样本越界".to_string());
                }
                for j in 0..enc_len {
                    data[off + pos + j] ^= ks[pos + j];
                }
                pos += enc_len;
                i += 2;
            }
        }
    }

    for t in &traks {
        patch_stbl(data, t.stbl);
    }
    if patch_hevc {
        if let Some((nal_len_size, level)) = patch_hevc_level(data) {
            for t in &traks {
                if !t.has_hvcc {
                    continue;
                }
                let offs = t.sample_offsets();
                let n = offs.len().min(t.sizes.len());
                for k in 0..n {
                    let off = offs[k];
                    let size = t.sizes[k];
                    if off >= 0 && (off as usize) + size <= data.len() {
                        let s = off as usize;
                        patch_inband_hevc_sample(&mut data[s..s + size], nal_len_size, level);
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Sample {
    off: i64,
    size: usize,
    iv: Vec<u8>,
    subs: Vec<usize>,
    is_hevc: bool,
}

pub struct CencIndex {
    moov: Vec<u8>,
    offset: i64,
    key: [u8; 16],
    samples: Vec<Sample>,
    hevc_patch: Option<(usize, u8)>,
}

impl CencIndex {
    pub fn new(moov: &[u8], offset: i64, key: &[u8; 16]) -> Result<Self, String> {
        Self::new_with_options(moov, offset, key, hevc_level_patch_enabled())
    }

    pub fn new_with_options(
        moov: &[u8],
        offset: i64,
        key: &[u8; 16],
        patch_hevc: bool,
    ) -> Result<Self, String> {
        let mut data = moov.to_vec();
        let top = find_box(&data, 0, data.len(), T_MOOV)
            .ok_or_else(|| "缺少视频索引".to_string())?;
        let mut samples = Vec::new();
        let mut tracks = 0usize;
        let mut stbls = Vec::new();

        for b in boxes(&data, top.pay_start, top.end) {
            if b.typ != T_TRAK {
                continue;
            }
            let Some(t) = parse_trak(&data, b) else {
                continue;
            };
            tracks += 1;
            let offsets = t.sample_offsets();
            if !t.ivs.is_empty() && t.ivs.len() != offsets.len() {
                return Err("视频加密样本索引不完整".to_string());
            }
            for (i, iv) in t.ivs.iter().enumerate() {
                if i >= offsets.len() {
                    return Err("视频样本越界".to_string());
                }
                let subs = t.subs.get(i).cloned().unwrap_or_default();
                samples.push(Sample {
                    off: offsets[i],
                    size: t.sizes[i],
                    iv: iv.clone(),
                    subs,
                    is_hevc: t.has_hvcc,
                });
            }
            stbls.push(t.stbl);
        }

        if tracks == 0 || samples.is_empty() {
            return Err("缺少加密视频样本".to_string());
        }
        for stbl in stbls {
            patch_stbl(&mut data, stbl);
        }
        let hevc_patch = if patch_hevc {
            patch_hevc_level(&mut data)
        } else {
            None
        };
        samples.sort_by_key(|s| s.off);
        Ok(Self {
            moov: data,
            offset,
            key: *key,
            samples,
            hevc_patch,
        })
    }

    /// 若当前流式块末尾恰好截断了某个 HEVC 样本的前 256 字节（可能包含带内 VPS/SPS），
    /// 返回建议延后到下一块一起处理的尾部字节数，避免跨 TCP 分片漏修带内参数集。
    pub fn hevc_trailing_split(&self, offset: i64, len: usize) -> usize {
        if self.hevc_patch.is_none() || len == 0 {
            return 0;
        }
        let end = offset + len as i64;
        let after = self.samples.partition_point(|s| s.off < end);
        if after == 0 {
            return 0;
        }
        let last = &self.samples[after - 1];
        if !last.is_hevc || last.off < offset {
            return 0;
        }
        let head_limit = last.off + (last.size as i64).min(256);
        if end < head_limit {
            ((end - last.off) as usize).min(len)
        } else {
            0
        }
    }

    pub fn transform(&self, data: &mut [u8], offset: i64) -> Result<(), String> {
        let end = offset + data.len() as i64;
        let mut at = self
            .samples
            .partition_point(|s| s.off + s.size as i64 <= offset);
        while at < self.samples.len() {
            let s = &self.samples[at];
            if s.off >= end {
                break;
            }
            if s.subs.is_empty() {
                self.crypt(data, offset, s, 0, s.size);
            } else {
                let mut pos = 0usize;
                let mut j = 0usize;
                while j + 1 < s.subs.len() {
                    let clear = s.subs[j];
                    let encrypted = s.subs[j + 1];
                    if clear > s.size.saturating_sub(pos)
                        || encrypted > s.size.saturating_sub(pos + clear)
                    {
                        return Err("视频子样本越界".to_string());
                    }
                    pos += clear;
                    self.crypt(data, offset, s, pos, encrypted);
                    pos += encrypted;
                    j += 2;
                }
            }
            if let Some((nal_len_size, level)) = self.hevc_patch {
                if s.is_hevc && s.off >= offset {
                    let rel_start = (s.off - offset) as usize;
                    let rel_end = ((s.off + s.size as i64).min(end) - offset) as usize;
                    if rel_start < rel_end && rel_end <= data.len() {
                        patch_inband_hevc_sample(&mut data[rel_start..rel_end], nal_len_size, level);
                    }
                }
            }
            at += 1;
        }
        let a = offset.max(self.offset);
        let b = end.min(self.offset + self.moov.len() as i64);
        if a < b {
            let dst_s = (a - offset) as usize;
            let dst_e = (b - offset) as usize;
            let src_s = (a - self.offset) as usize;
            let src_e = (b - self.offset) as usize;
            data[dst_s..dst_e].copy_from_slice(&self.moov[src_s..src_e]);
        }
        Ok(())
    }

    fn crypt(&self, data: &mut [u8], offset: i64, s: &Sample, start: usize, size: usize) {
        let a = offset.max(s.off + start as i64);
        let b = (offset + data.len() as i64).min(s.off + (start + size) as i64);
        if a >= b {
            return;
        }
        let skip = (a - s.off) as u64;
        let mut iv = [0u8; 16];
        let copy_len = s.iv.len().min(8);
        iv[..copy_len].copy_from_slice(&s.iv[..copy_len]);
        let mut carry = skip / 16;
        for i in (0..16).rev() {
            if carry == 0 {
                break;
            }
            let v = (iv[i] as u64) + (carry & 255);
            iv[i] = v as u8;
            carry = (carry >> 8) + (v >> 8);
        }
        let mut cipher = Aes128Ctr::new(&self.key.into(), &iv.into());
        let mut prefix = vec![0u8; (skip % 16) as usize];
        if !prefix.is_empty() {
            cipher.apply_keystream(&mut prefix);
        }
        let s_idx = (a - offset) as usize;
        let e_idx = (b - offset) as usize;
        cipher.apply_keystream(&mut data[s_idx..e_idx]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(t: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len());
        v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        v.extend_from_slice(t);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn hevc_level_matches_resolution() {
        assert_eq!(hevc_level_idc_for(1080, 1920, 8), 150);
        assert_eq!(hevc_level_idc_for(1080, 1920, 6), 123);
        assert_eq!(hevc_level_idc_for(720, 1280, 7), 120);
        assert_eq!(hevc_level_idc_for(962, 540, 7), 93);
        assert_eq!(hevc_level_idc_for(3840, 2160, 6), 153);
    }

    #[test]
    fn patches_bogus_hevc_level() {
        // 最小 SPS：NAL 头 2 字节 + RBSP 13 字节（level 在 RBSP 第 13 字节）。
        let mut sps = vec![
            0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xBA,
        ];
        // 真实 1080p VPS（含 vps_max_dec_pic_buffering_minus1 = 7 -> DPB = 8）。
        let mut vps = vec![
            0x40, 0x01, 0x0c, 0x02, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0xba, 0x00, 0x00, 0x88, 0x24, 0x41, 0x60,
            0x48,
        ];
        assert_eq!(parse_vps_max_dpb(&vps), Some(8));

        let mut hvcc_payload = vec![0u8; 23];
        hvcc_payload[0] = 1;
        hvcc_payload[1] = 1;
        hvcc_payload[12] = 0xBA;
        hvcc_payload[22] = 2; // VPS + SPS 两个数组
        hvcc_payload.push(0x20); // nal_unit_type = 32 (VPS)
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(vps.len() as u16).to_be_bytes());
        let vps_len = vps.len();
        hvcc_payload.append(&mut vps);
        hvcc_payload.push(0x21); // nal_unit_type = 33 (SPS)
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        hvcc_payload.append(&mut sps);
        let hvcc = bx(b"hvcC", &hvcc_payload);

        let mut entry_payload = vec![0u8; 78];
        entry_payload[24..26].copy_from_slice(&1080u16.to_be_bytes());
        entry_payload[26..28].copy_from_slice(&1920u16.to_be_bytes());
        entry_payload.extend_from_slice(&hvcc);
        let entry = bx(b"hvc1", &entry_payload);

        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[7] = 1;
        stsd_payload.extend_from_slice(&entry);
        let stsd = bx(b"stsd", &stsd_payload);
        let stbl = bx(b"stbl", &stsd);
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &minf);
        let trak = bx(b"trak", &mdia);
        let mut moov = bx(b"moov", &trak);

        patch_hevc_level(&mut moov);
        let hv = moov.windows(4).position(|w| w == b"hvcC").unwrap();
        // 1080x1920 + 8 帧 DPB 需要 Level 5.0 (150)，不能被降到 Level 4.1 (123)。
        assert_eq!(moov[hv + 4 + 12], 150);
        // VPS 里也必须同步，否则参数集等级不一致会让解码器拒绝初始化。
        let vps_at = moov
            .windows(6)
            .position(|w| w == b"\x40\x01\x0c\x02\xff\xff")
            .unwrap();
        assert_eq!(moov[vps_at + 21], 150);
        assert_eq!(vps_len, 29);
        assert_eq!(moov[moov.len() - 1], 150);
    }

    #[test]
    fn patches_hvcc_and_inband_sps_consistently() {
        let sps_init = vec![
            0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xBA,
        ];
        // 无 ordering info 时保守回退 required_dpb = 8，因此 1920x1080 -> Level 5.0 (150)。
        let vps_init = vec![
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xBA,
        ];
        let mut hvcc_payload = vec![0u8; 23];
        hvcc_payload[0] = 1;
        hvcc_payload[1] = 1;
        hvcc_payload[12] = 0xBA;
        hvcc_payload[21] = 0x03; // lengthSizeMinusOne = 3 -> 4-byte NAL length prefix
        hvcc_payload[22] = 2;
        hvcc_payload.push(0x20);
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(vps_init.len() as u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&vps_init);
        hvcc_payload.push(0x21);
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(sps_init.len() as u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&sps_init);
        let hvcc = bx(b"hvcC", &hvcc_payload);

        let mut entry_payload = vec![0u8; 78];
        entry_payload[24..26].copy_from_slice(&1920u16.to_be_bytes());
        entry_payload[26..28].copy_from_slice(&1080u16.to_be_bytes());
        entry_payload.extend_from_slice(&hvcc);
        let entry = bx(b"hvc1", &entry_payload);

        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[7] = 1;
        stsd_payload.extend_from_slice(&entry);
        let stsd = bx(b"stsd", &stsd_payload);
        let stbl = bx(b"stbl", &stsd);
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &minf);
        let trak = bx(b"trak", &mdia);
        let mut moov = bx(b"moov", &trak);

        let (nal_len_size, level) = patch_hevc_level(&mut moov).expect("should patch");
        assert_eq!(nal_len_size, 4);
        assert_eq!(level, 150);

        // Construct an in-band mdat sample: length-prefixed VPS + SPS + IDR VCL NAL
        let mut sample = Vec::new();
        sample.extend_from_slice(&(vps_init.len() as u32).to_be_bytes());
        sample.extend_from_slice(&vps_init);
        sample.extend_from_slice(&(sps_init.len() as u32).to_be_bytes());
        sample.extend_from_slice(&sps_init);
        let vcl = vec![0x26, 0x01, 0xAA, 0xBB]; // nal_type = 19 (IDR_W_RADL)
        sample.extend_from_slice(&(vcl.len() as u32).to_be_bytes());
        sample.extend_from_slice(&vcl);
        let orig_len = sample.len();

        patch_inband_hevc_sample(&mut sample, nal_len_size, level);
        assert_eq!(sample.len(), orig_len);
        // Check in-band VPS & SPS level bytes match moov/hvcC (150) and VCL payload untouched
        assert_eq!(sample[4 + vps_init.len() - 1], 150);
        assert_eq!(sample[4 + vps_init.len() + 4 + sps_init.len() - 1], 150);
        assert_eq!(&sample[sample.len() - 4..], &vcl[..]);
    }

    #[test]
    fn skips_hevc_patch_when_disabled() {
        let sps_init = vec![
            0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xBA,
        ];
        let vps_init = vec![
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xBA,
        ];
        let mut hvcc_payload = vec![0u8; 23];
        hvcc_payload[0] = 1;
        hvcc_payload[1] = 1;
        hvcc_payload[12] = 0xBA;
        hvcc_payload[21] = 0x03;
        hvcc_payload[22] = 2;
        hvcc_payload.push(0x20);
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(vps_init.len() as u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&vps_init);
        hvcc_payload.push(0x21);
        hvcc_payload.extend_from_slice(&(1u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&(sps_init.len() as u16).to_be_bytes());
        hvcc_payload.extend_from_slice(&sps_init);
        let hvcc = bx(b"hvcC", &hvcc_payload);

        let mut entry_payload = vec![0u8; 78];
        entry_payload[24..26].copy_from_slice(&1920u16.to_be_bytes());
        entry_payload[26..28].copy_from_slice(&1080u16.to_be_bytes());
        entry_payload.extend_from_slice(&hvcc);
        let entry = bx(b"hev1", &entry_payload);

        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[7] = 1;
        stsd_payload.extend_from_slice(&entry);
        let stsd = bx(b"stsd", &stsd_payload);

        // Minimal stsz (1 sample, size 16), stsc (1 entry: first_chunk=1, samples=1, desc=1),
        // stco (1 chunk at offset 1000), senc (1 sample with 8-byte IV)
        let mut stsz_p = vec![0u8; 16];
        stsz_p[8..12].copy_from_slice(&1u32.to_be_bytes());
        stsz_p[12..16].copy_from_slice(&16u32.to_be_bytes());
        let stsz = bx(b"stsz", &stsz_p);

        let mut stsc_p = vec![0u8; 20];
        stsc_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsc_p[8..12].copy_from_slice(&1u32.to_be_bytes());
        stsc_p[12..16].copy_from_slice(&1u32.to_be_bytes());
        stsc_p[16..20].copy_from_slice(&1u32.to_be_bytes());
        let stsc = bx(b"stsc", &stsc_p);

        let mut stco_p = vec![0u8; 12];
        stco_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stco_p[8..12].copy_from_slice(&1000u32.to_be_bytes());
        let stco = bx(b"stco", &stco_p);

        let mut senc_p = vec![0u8; 16];
        senc_p[4..8].copy_from_slice(&1u32.to_be_bytes()); // sample_count = 1
        // 8-byte IV all zeros
        let senc = bx(b"senc", &senc_p);

        let mut stbl_p = Vec::new();
        stbl_p.extend_from_slice(&stsd);
        stbl_p.extend_from_slice(&stsz);
        stbl_p.extend_from_slice(&stsc);
        stbl_p.extend_from_slice(&stco);
        stbl_p.extend_from_slice(&senc);
        let stbl = bx(b"stbl", &stbl_p);
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &minf);
        let trak = bx(b"trak", &mdia);
        let moov = bx(b"moov", &trak);

        let key = [0x11u8; 16];
        let idx_off = CencIndex::new_with_options(&moov, 0, &key, false).expect("index without hevc patch");
        assert!(idx_off.hevc_patch.is_none());
        assert_eq!(idx_off.hevc_trailing_split(990, 20), 0);
        let hv_off = idx_off.moov.windows(4).position(|w| w == b"hvcC").unwrap();
        assert_eq!(idx_off.moov[hv_off + 4 + 12], 0xBA);

        let idx_on = CencIndex::new_with_options(&moov, 0, &key, true).expect("index with hevc patch");
        assert_eq!(idx_on.hevc_patch, Some((4, 150)));
        let hv_on = idx_on.moov.windows(4).position(|w| w == b"hvcC").unwrap();
        assert_eq!(idx_on.moov[hv_on + 4 + 12], 150);
    }
}
