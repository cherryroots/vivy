//! Pure, panic-free local image provenance and AI-generator metadata inspector.
//!
//! Parses raw PNG, JPEG, and WebP bytes without allocating unbounded buffers or
//! depending on external crates. Looks for C2PA manifests, IPTC
//! `DigitalSourceType` assertions, XMP/EXIF generator tags, and format-specific
//! AI tool metadata (Stable Diffusion / Automatic1111 / Forge, ComfyUI,
//! NovelAI, InvokeAI, Midjourney, etc.).

/// Provenance verdict derived strictly from embedded file metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProvenanceVerdict {
    AiGenerated,
    AiEdited,
    CameraCapture,
    #[default]
    None,
}

/// Summary of provenance and AI-generator signals found in an image's metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataReport {
    pub verdict: ProvenanceVerdict,
    pub generator: Option<String>,
    pub has_c2pa: bool,
    pub signals: Vec<String>,
}

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SOI: &[u8; 2] = &[0xFF, 0xD8];
const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_EXT_HEADER: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const EXIF_HEADER: &[u8] = b"Exif\0\0";

/// Upper bounds to keep untrusted or pathological inputs fast and bounded.
const MAX_CHUNKS: usize = 2_048;
const MAX_IFD_ENTRIES: usize = 256;
const MAX_PAYLOAD_BYTES: usize = 512 * 1024;
const MAX_TOTAL_SCANNED_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIGNALS: usize = 5;

/// Inspect raw PNG, JPEG, or WebP bytes for embedded AI provenance metadata.
pub fn inspect(bytes: &[u8]) -> MetadataReport {
    let mut state = Inspector::default();

    if bytes.starts_with(PNG_SIGNATURE) {
        inspect_png(bytes, &mut state);
    } else if bytes.starts_with(JPEG_SOI) {
        inspect_jpeg(bytes, &mut state);
    } else if is_webp(bytes) {
        inspect_webp(bytes, &mut state);
    }

    state.finish()
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

// ---------------------------------------------------------------------------
// Accumulator state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Inspector {
    verdict: ProvenanceVerdict,
    verdict_explicit: bool,
    generator: Option<String>,
    generator_specificity: u8,
    has_c2pa: bool,
    saw_c2pa_google: bool,
    signals: Vec<String>,
    scanned_bytes: usize,
}

impl Inspector {
    fn budget_slice<'a>(&mut self, data: &'a [u8]) -> &'a [u8] {
        let remaining = MAX_TOTAL_SCANNED_BYTES.saturating_sub(self.scanned_bytes);
        let limit = data.len().min(MAX_PAYLOAD_BYTES).min(remaining);
        self.scanned_bytes = self.scanned_bytes.saturating_add(limit);
        &data[..limit]
    }

    fn set_explicit_verdict(&mut self, verdict: ProvenanceVerdict) {
        if !self.verdict_explicit || verdict_rank(verdict) > verdict_rank(self.verdict) {
            self.verdict = verdict;
            self.verdict_explicit = true;
        }
    }

    fn set_inferred_ai_generated(&mut self) {
        if self.verdict == ProvenanceVerdict::None {
            self.verdict = ProvenanceVerdict::AiGenerated;
        }
    }

    fn set_generator(&mut self, name: &str, specificity: u8) {
        if specificity > self.generator_specificity {
            self.generator = Some(name.to_owned());
            self.generator_specificity = specificity;
        }
    }

    fn push_signal(&mut self, signal: impl Into<String>) {
        if self.signals.len() >= MAX_SIGNALS {
            return;
        }
        let signal = signal.into();
        if !self.signals.iter().any(|existing| existing == &signal) {
            self.signals.push(signal);
        }
    }

    fn finish(mut self) -> MetadataReport {
        if self.generator.is_none()
            && self.saw_c2pa_google
            && matches!(
                self.verdict,
                ProvenanceVerdict::AiGenerated | ProvenanceVerdict::AiEdited
            )
        {
            self.set_generator("Google AI", 1);
            self.push_signal("Generator: Google AI");
        }
        MetadataReport {
            verdict: self.verdict,
            generator: self.generator,
            has_c2pa: self.has_c2pa,
            signals: self.signals,
        }
    }
}

fn verdict_rank(verdict: ProvenanceVerdict) -> u8 {
    match verdict {
        ProvenanceVerdict::None => 0,
        ProvenanceVerdict::CameraCapture => 1,
        ProvenanceVerdict::AiEdited => 2,
        ProvenanceVerdict::AiGenerated => 3,
    }
}

// ---------------------------------------------------------------------------
// PNG parser
// ---------------------------------------------------------------------------

fn inspect_png(bytes: &[u8], state: &mut Inspector) {
    let mut pos = PNG_SIGNATURE.len();
    let mut chunks = 0usize;

    while chunks < MAX_CHUNKS {
        let Some(header) = bytes.get(pos..pos.saturating_add(8)) else {
            break;
        };
        if header.len() < 8 {
            break;
        }

        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = [header[4], header[5], header[6], header[7]];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            break;
        };
        let Some(data) = bytes.get(data_start..data_end) else {
            break;
        };

        chunks += 1;

        match &kind {
            b"IEND" => break,
            b"IDAT" => {}
            b"caBX" => {
                state.has_c2pa = true;
                state.push_signal("C2PA manifest (PNG caBX)");
                inspect_c2pa_payload(data, state);
            }
            b"tEXt" => inspect_png_text_chunk(data, state),
            b"iTXt" => inspect_png_itxt_chunk(data, state),
            b"zTXt" => inspect_png_ztxt_chunk(data, state),
            b"eXIf" => inspect_exif(data, state),
            _ => {}
        }

        // Advance past the 4-byte CRC.
        let Some(next) = data_end.checked_add(4) else {
            break;
        };
        pos = next;
    }
}

fn inspect_png_text_chunk(data: &[u8], state: &mut Inspector) {
    let Some(nul) = data.iter().position(|&b| b == 0) else {
        return;
    };
    let keyword = String::from_utf8_lossy(&data[..nul]);
    let value_bytes = state.budget_slice(&data[nul + 1..]);
    let value = String::from_utf8_lossy(value_bytes);
    inspect_png_keyword_value(&keyword, &value, state);
}

fn inspect_png_itxt_chunk(data: &[u8], state: &mut Inspector) {
    let Some(nul) = data.iter().position(|&b| b == 0) else {
        return;
    };
    let keyword = String::from_utf8_lossy(&data[..nul]);
    let rest = &data[nul + 1..];
    if rest.len() < 2 {
        return;
    }
    let compression_flag = rest[0];
    let after_flags = &rest[2..];

    if compression_flag != 0 {
        // Compressed iTXt (zlib); skip body cleanly without external decompression deps,
        // but still recognize unambiguous AI-only keywords.
        inspect_compressed_png_keyword(&keyword, state);
        return;
    }

    // Skip language_tag\0 and translated_keyword\0.
    let Some(lang_nul) = after_flags.iter().position(|&b| b == 0) else {
        return;
    };
    let after_lang = &after_flags[lang_nul + 1..];
    let Some(trans_nul) = after_lang.iter().position(|&b| b == 0) else {
        return;
    };
    let text_bytes = state.budget_slice(&after_lang[trans_nul + 1..]);
    let text = String::from_utf8_lossy(text_bytes);
    inspect_png_keyword_value(&keyword, &text, state);
}

fn inspect_png_ztxt_chunk(data: &[u8], state: &mut Inspector) {
    let Some(nul) = data.iter().position(|&b| b == 0) else {
        return;
    };
    let keyword = String::from_utf8_lossy(&data[..nul]);
    // Skip compressed zTXt payload cleanly (no flate2 dependency), checking
    // only unambiguous AI-only chunk keywords.
    inspect_compressed_png_keyword(&keyword, state);
}

fn inspect_compressed_png_keyword(keyword: &str, state: &mut Inspector) {
    let key_lower = keyword.trim().to_ascii_lowercase();
    if key_lower == "invokeai_metadata" || key_lower == "sd-metadata" {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("InvokeAI", 3);
        state.push_signal("InvokeAI metadata (PNG)");
    }
}

fn inspect_png_keyword_value(keyword: &str, value: &str, state: &mut Inspector) {
    let key_lower = keyword.trim().to_ascii_lowercase();

    if key_lower == "xml:com.adobe.xmp" {
        inspect_xmp(value, state);
        return;
    }

    if key_lower == "invokeai_metadata" || key_lower == "sd-metadata" {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("InvokeAI", 3);
        state.push_signal("InvokeAI metadata (PNG)");
        return;
    }

    if key_lower == "parameters" && looks_like_sd_parameters(value) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("Stable Diffusion", 2);
        state.push_signal("Stable Diffusion parameters (PNG)");
        return;
    }

    if key_lower == "prompt" && looks_like_comfyui_prompt(value) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("ComfyUI", 3);
        state.push_signal("ComfyUI prompt metadata (PNG)");
        return;
    }

    if key_lower == "workflow" && looks_like_comfyui_workflow(value) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("ComfyUI", 3);
        state.push_signal("ComfyUI workflow metadata (PNG)");
        return;
    }

    if key_lower == "job id" && !value.trim().is_empty() {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("Midjourney", 3);
        state.push_signal("Midjourney Job ID (PNG)");
        return;
    }

    let val_lower = value.to_ascii_lowercase();

    if key_lower == "software" {
        if val_lower.contains("novelai") {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("NovelAI", 3);
            state.push_signal("NovelAI software tag (PNG)");
            return;
        }
        inspect_text_markers(&val_lower, false, true, state);
        return;
    }

    if key_lower == "source" {
        if val_lower.contains("novelai") {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("NovelAI", 3);
            state.push_signal("NovelAI source tag (PNG)");
            return;
        }
        if val_lower.contains("stable diffusion") {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("Stable Diffusion", 2);
            state.push_signal("Stable Diffusion source tag (PNG)");
            return;
        }
        inspect_text_markers(&val_lower, false, true, state);
        return;
    }

    if matches!(key_lower.as_str(), "description" | "author" | "comment") {
        if val_lower.contains("midjourney") {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("Midjourney", 3);
            state.push_signal("Midjourney metadata (PNG)");
            return;
        }
        if key_lower == "description" && val_lower.contains("job id:") {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("Midjourney", 3);
            state.push_signal("Midjourney Job ID (PNG)");
            return;
        }
        if key_lower == "author" && is_midjourney_author(&val_lower) {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("Midjourney", 3);
            state.push_signal("Midjourney author tag (PNG)");
            return;
        }
        if key_lower == "comment" && looks_like_sd_parameters(value) {
            state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
            state.set_generator("Stable Diffusion", 2);
            state.push_signal("Stable Diffusion parameters (PNG)");
            return;
        }
    }

    // Fallback: check structured provenance tags (IPTC / C2PA / unambiguous generators).
    let allow_short_gen = matches!(
        key_lower.as_str(),
        "creator" | "creatortool" | "generator" | "software" | "source" | "credit"
    );
    inspect_text_markers(&val_lower, false, allow_short_gen, state);
}

fn is_midjourney_author(val_lower: &str) -> bool {
    let trimmed = val_lower.trim();
    trimmed == "mj"
        || trimmed.starts_with("mj ")
        || trimmed.starts_with("mj-")
        || trimmed.starts_with("mj_")
        || trimmed.contains("midjourney")
}

// ---------------------------------------------------------------------------
// JPEG parser
// ---------------------------------------------------------------------------

fn inspect_jpeg(bytes: &[u8], state: &mut Inspector) {
    let mut pos = JPEG_SOI.len();
    let mut segments = 0usize;

    while pos < bytes.len() && segments < MAX_CHUNKS {
        // Find next marker prefix 0xFF.
        if bytes[pos] != 0xFF {
            pos += 1;
            continue;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        let marker = bytes[pos];
        pos += 1;

        // End of Image (EOI) or Start of Scan (SOS): stop before image entropy data.
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        // Standalone markers without length field (stuffing 0x00, TEM 0x01, RST0..7, SOI).
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }

        let Some(len_bytes) = bytes.get(pos..pos.saturating_add(2)) else {
            break;
        };
        if len_bytes.len() < 2 {
            break;
        }
        let seg_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
        if seg_len < 2 {
            break;
        }

        let payload_start = pos + 2;
        let payload_len = seg_len - 2;
        let Some(payload_end) = payload_start.checked_add(payload_len) else {
            break;
        };
        let Some(payload) = bytes.get(payload_start..payload_end) else {
            break;
        };

        segments += 1;

        match marker {
            // APP1: XMP or EXIF
            0xE1 => inspect_jpeg_app1(payload, state),
            // APP11: JPEG XT / JUMBF / C2PA
            0xEB => inspect_jpeg_app11(payload, state),
            // COM: JPEG comment (some SD / ComfyUI tools embed parameters here)
            0xFE => {
                let slice = state.budget_slice(payload);
                let text = String::from_utf8_lossy(slice);
                inspect_freeform_comment(&text, "JPEG", state);
            }
            _ => {}
        }

        pos = payload_end;
    }
}

fn inspect_jpeg_app1(payload: &[u8], state: &mut Inspector) {
    if let Some(xmp_bytes) = payload.strip_prefix(XMP_HEADER) {
        let slice = state.budget_slice(xmp_bytes);
        let text = String::from_utf8_lossy(slice);
        inspect_xmp(&text, state);
    } else if let Some(ext_rest) = payload.strip_prefix(XMP_EXT_HEADER) {
        // Extended XMP header: 32-byte GUID + 4-byte total length + 4-byte offset = 40 bytes.
        if let Some(xmp_bytes) = ext_rest.get(40..) {
            let slice = state.budget_slice(xmp_bytes);
            let text = String::from_utf8_lossy(slice);
            inspect_xmp(&text, state);
        }
    } else if let Some(exif_bytes) = payload.strip_prefix(EXIF_HEADER) {
        inspect_exif(exif_bytes, state);
    }
}

fn inspect_jpeg_app11(payload: &[u8], state: &mut Inspector) {
    let slice = state.budget_slice(payload);
    let printable = extract_printable_lower(slice);
    let has_jumbf = printable.contains("jumb") || printable.contains("jumd");
    let has_c2pa_marker =
        printable.contains("c2pa") || (has_jumbf && printable.contains("urn:uuid"));

    if has_c2pa_marker {
        state.has_c2pa = true;
        state.push_signal("C2PA manifest (JPEG APP11)");
    }

    // Always inspect APP11 printable strings so multi-segment C2PA manifests
    // (where continuation packets carry CBOR/JSON assertions) are still scanned.
    inspect_c2pa_printable(&printable, has_c2pa_marker || state.has_c2pa, state);
}

// ---------------------------------------------------------------------------
// WebP parser
// ---------------------------------------------------------------------------

fn inspect_webp(bytes: &[u8], state: &mut Inspector) {
    let mut pos = 12usize;
    let mut chunks = 0usize;

    while chunks < MAX_CHUNKS {
        let Some(header) = bytes.get(pos..pos.saturating_add(8)) else {
            break;
        };
        if header.len() < 8 {
            break;
        }

        let fourcc = [header[0], header[1], header[2], header[3]];
        let chunk_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(chunk_size) else {
            break;
        };
        let Some(data) = bytes.get(data_start..data_end) else {
            break;
        };

        chunks += 1;

        match &fourcc {
            b"C2PA" => {
                state.has_c2pa = true;
                state.push_signal("C2PA manifest (WebP)");
                inspect_c2pa_payload(data, state);
            }
            b"JUMB" => {
                let slice = state.budget_slice(data);
                let printable = extract_printable_lower(slice);
                let is_c2pa = printable.contains("c2pa") || printable.contains("urn:uuid");
                if is_c2pa {
                    state.has_c2pa = true;
                    state.push_signal("C2PA manifest (WebP JUMB)");
                }
                inspect_c2pa_printable(&printable, is_c2pa || state.has_c2pa, state);
            }
            b"XMP " => {
                let slice = state.budget_slice(data);
                let text = String::from_utf8_lossy(slice);
                inspect_xmp(&text, state);
            }
            b"EXIF" => {
                let exif_bytes = data.strip_prefix(EXIF_HEADER).unwrap_or(data);
                inspect_exif(exif_bytes, state);
            }
            _ => {}
        }

        // RIFF chunks are padded to an even byte boundary.
        let pad = chunk_size & 1;
        let Some(next) = data_end.checked_add(pad) else {
            break;
        };
        pos = next;
    }
}

// ---------------------------------------------------------------------------
// EXIF / TIFF parser
// ---------------------------------------------------------------------------

fn inspect_exif(raw: &[u8], state: &mut Inspector) {
    let tiff = raw.strip_prefix(EXIF_HEADER).unwrap_or(raw);

    let little_endian = match tiff.get(0..4) {
        Some(b"II\x2a\x00") => true,
        Some(b"MM\x00\x2a") => false,
        _ => {
            // Fallback for simplified/non-TIFF EXIF blobs: scan ASCII strings safely.
            let slice = state.budget_slice(tiff);
            let printable = extract_printable_lower(slice);
            inspect_text_markers(&printable, false, false, state);
            return;
        }
    };

    let Some(ifd0_offset) = read_u32(tiff, 4, little_endian) else {
        return;
    };
    parse_tiff_ifd(tiff, ifd0_offset as usize, little_endian, 0, state);
}

fn parse_tiff_ifd(
    tiff: &[u8],
    offset: usize,
    little_endian: bool,
    depth: u8,
    state: &mut Inspector,
) {
    if depth > 2 {
        return;
    }
    let Some(raw_count) = read_u16(tiff, offset, little_endian) else {
        return;
    };
    let count = (raw_count as usize).min(MAX_IFD_ENTRIES);

    for i in 0..count {
        let Some(entry_off) = offset.checked_add(2).and_then(|o| o.checked_add(i * 12)) else {
            break;
        };
        if entry_off.saturating_add(12) > tiff.len() {
            break;
        }

        let Some(tag) = read_u16(tiff, entry_off, little_endian) else {
            break;
        };
        let Some(field_type) = read_u16(tiff, entry_off + 2, little_endian) else {
            break;
        };
        let Some(value_count) = read_u32(tiff, entry_off + 4, little_endian) else {
            break;
        };

        // Follow Exif Sub-IFD pointer (contains UserComment).
        if tag == 0x8769 && depth == 0 {
            if let Some(sub_offset) = read_u32(tiff, entry_off + 8, little_endian) {
                parse_tiff_ifd(tiff, sub_offset as usize, little_endian, depth + 1, state);
            }
            continue;
        }

        let interesting = matches!(
            tag,
            0x010E // ImageDescription
                | 0x010F // Make
                | 0x0110 // Model
                | 0x0131 // Software
                | 0x013B // Artist
                | 0x02BC // XMLPacket (XMP)
                | 0x8298 // Copyright
                | 0x9286 // UserComment
        );
        if !interesting {
            continue;
        }

        // Only read 1-byte element types (BYTE = 1, ASCII = 2, UNDEFINED = 7).
        if !matches!(field_type, 1 | 2 | 7) || value_count == 0 {
            continue;
        }

        let byte_len = (value_count as usize).min(MAX_PAYLOAD_BYTES);
        let raw_value = if (value_count as usize) <= 4 {
            let end = entry_off + 8 + byte_len;
            tiff.get(entry_off + 8..end)
        } else if let Some(val_off) = read_u32(tiff, entry_off + 8, little_endian) {
            let start = val_off as usize;
            start
                .checked_add(byte_len)
                .and_then(|end| tiff.get(start..end))
        } else {
            None
        };

        let Some(val_bytes) = raw_value else {
            continue;
        };
        let budgeted = state.budget_slice(val_bytes);

        match tag {
            0x02BC => {
                let text = String::from_utf8_lossy(budgeted);
                inspect_xmp(&text, state);
            }
            0x9286 => {
                let text = decode_exif_user_comment(budgeted, little_endian);
                inspect_freeform_comment(&text, "EXIF", state);
            }
            0x010E => {
                let trimmed = trim_nul_bytes(budgeted);
                let text = String::from_utf8_lossy(trimmed);
                inspect_freeform_comment(&text, "EXIF", state);
            }
            0x0131 | 0x013B | 0x8298 => {
                let trimmed = trim_nul_bytes(budgeted);
                let lower = String::from_utf8_lossy(trimmed).to_ascii_lowercase();
                inspect_text_markers(&lower, false, tag == 0x0131, state);
            }
            0x010F | 0x0110 => {
                // Make / Model: skip bare "Google" (Pixel phones), only match unambiguous AI names.
                let trimmed = trim_nul_bytes(budgeted);
                let lower = String::from_utf8_lossy(trimmed).to_ascii_lowercase();
                inspect_text_markers(&lower, false, false, state);
            }
            _ => {}
        }
    }
}

fn decode_exif_user_comment(bytes: &[u8], tiff_le: bool) -> String {
    if let Some(rest) = bytes.strip_prefix(b"ASCII\0\0\0") {
        return String::from_utf8_lossy(trim_nul_bytes(rest)).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(b"UNICODE\0") {
        // Heuristic for UTF-16BE vs UTF-16LE (many SD tools write UTF-16BE even in LE TIFFs).
        let mut even_nuls = 0usize;
        let mut odd_nuls = 0usize;
        for (idx, &b) in rest.iter().take(64).enumerate() {
            if b == 0 {
                if idx % 2 == 0 {
                    even_nuls += 1;
                } else {
                    odd_nuls += 1;
                }
            }
        }
        let use_le = if even_nuls == odd_nuls {
            tiff_le
        } else {
            odd_nuls > even_nuls
        };
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if use_le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .take_while(|&u| u != 0)
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(trim_nul_bytes(bytes)).into_owned()
}

fn trim_nul_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some(&0) = bytes.last() {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn read_u16(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(if little_endian {
        u16::from_le_bytes([slice[0], slice[1]])
    } else {
        u16::from_be_bytes([slice[0], slice[1]])
    })
}

fn read_u32(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(if little_endian {
        u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
    } else {
        u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
    })
}

// ---------------------------------------------------------------------------
// Payload & signal inspectors (C2PA / XMP / text / freeform comments)
// ---------------------------------------------------------------------------

fn inspect_c2pa_payload(data: &[u8], state: &mut Inspector) {
    let slice = state.budget_slice(data);
    let printable = extract_printable_lower(slice);
    inspect_c2pa_printable(&printable, true, state);
}

fn inspect_c2pa_printable(printable_lower: &str, in_c2pa: bool, state: &mut Inspector) {
    inspect_text_markers(printable_lower, in_c2pa, in_c2pa, state);
}

fn inspect_xmp(xmp: &str, state: &mut Inspector) {
    let lower = xmp.to_ascii_lowercase();
    inspect_text_markers(&lower, false, true, state);
}

fn inspect_freeform_comment(text: &str, container: &str, state: &mut Inspector) {
    if looks_like_sd_parameters(text) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("Stable Diffusion", 2);
        state.push_signal(format!("Stable Diffusion parameters ({container})"));
        return;
    }
    if looks_like_comfyui_prompt(text) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("ComfyUI", 3);
        state.push_signal(format!("ComfyUI prompt metadata ({container})"));
        return;
    }
    if looks_like_comfyui_workflow(text) {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("ComfyUI", 3);
        state.push_signal(format!("ComfyUI workflow metadata ({container})"));
        return;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("job id:") && lower.contains("midjourney") {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.set_generator("Midjourney", 3);
        state.push_signal(format!("Midjourney Job ID ({container})"));
        return;
    }
    inspect_text_markers(&lower, false, false, state);
}

/// Core text matcher shared across C2PA, XMP, EXIF, and PNG text chunks.
///
/// `in_c2pa`: true when scanning bytes from a C2PA/JUMBF container.
/// `allow_context_names`: true for structured metadata fields (XMP, Software, C2PA)
/// where shorter generator names like `"flux"` or `"firefly"` are unambiguous.
fn inspect_text_markers(
    lower: &str,
    in_c2pa: bool,
    allow_context_names: bool,
    state: &mut Inspector,
) {
    // 1. C2PA markers embedded in XMP/text/JUMBF.
    if lower.contains("c2pa.actions")
        || lower.contains("c2pa.claim")
        || lower.contains("c2pa.created")
        || lower.contains("c2pa.edited")
        || (lower.contains("c2pa") && lower.contains("urn:uuid"))
    {
        state.has_c2pa = true;
        if !in_c2pa {
            state.push_signal("C2PA metadata reference");
        }
    }

    // 2. IPTC DigitalSourceType URIs.
    // Check `compositeWithTrainedAlgorithmicMedia` separately so its suffix
    // never falsely triggers `trainedAlgorithmicMedia` or `algorithmicMedia`.
    if lower.contains("compositewithtrainedalgorithmicmedia") {
        state.set_explicit_verdict(ProvenanceVerdict::AiEdited);
        state.push_signal("IPTC DigitalSourceType: compositeWithTrainedAlgorithmicMedia");
    }
    if contains_without_prefix(lower, "trainedalgorithmicmedia", "compositewith") {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.push_signal("IPTC DigitalSourceType: trainedAlgorithmicMedia");
    }
    if contains_without_prefix(lower, "trainedalgorithmicdata", "compositewith") {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.push_signal("IPTC DigitalSourceType: trainedAlgorithmicData");
    }
    if contains_without_prefix(lower, "algorithmicmedia", "trained") {
        state.set_explicit_verdict(ProvenanceVerdict::AiGenerated);
        state.push_signal("IPTC DigitalSourceType: algorithmicMedia");
    }
    if contains_without_prefix(lower, "digitalcapture", "compositewith") {
        state.set_explicit_verdict(ProvenanceVerdict::CameraCapture);
        state.push_signal("IPTC DigitalSourceType: digitalCapture");
    }

    // 3. Known AI generator names.
    detect_generators(lower, in_c2pa, allow_context_names, state);
}

fn detect_generators(lower: &str, in_c2pa: bool, allow_context_names: bool, state: &mut Inspector) {
    // OpenAI / ChatGPT / DALL-E / GPT Image
    if lower.contains("openai")
        || lower.contains("chatgpt")
        || lower.contains("dall-e")
        || lower.contains("dall·e")
        || lower.contains("dalle")
        || lower.contains("gpt image")
        || lower.contains("gpt-image")
    {
        state.set_generator("OpenAI", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: OpenAI");
    }

    // Google AI / Imagen / Gemini / Made with Google AI
    if lower.contains("made with google ai")
        || lower.contains("google deepmind")
        || lower.contains("google ai")
        || contains_word_like(lower, "imagen", in_c2pa)
        || contains_word_like(lower, "gemini", in_c2pa)
    {
        state.set_generator("Google AI", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Google AI");
    } else if in_c2pa && contains_google_non_ca(lower) {
        // Defer attributing bare "Google" in C2PA until finish(), so Pixel
        // camera C2PA photos (digitalCapture) are not mislabeled as AI.
        state.saw_c2pa_google = true;
    }

    // Adobe Firefly
    if lower.contains("adobe firefly") || (in_c2pa && contains_word_like(lower, "firefly", true)) {
        state.set_generator("Adobe Firefly", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Adobe Firefly");
    }

    // Midjourney
    if lower.contains("midjourney") {
        state.set_generator("Midjourney", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Midjourney");
    }

    // Black Forest Labs / Flux
    if lower.contains("black forest labs")
        || lower.contains("flux.1")
        || lower.contains("flux.2")
        || lower.contains("flux-dev")
        || lower.contains("flux-schnell")
        || lower.contains("flux-pro")
        || (allow_context_names && contains_flux_token(lower, in_c2pa))
    {
        state.set_generator("Black Forest Labs / Flux", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Black Forest Labs / Flux");
    }

    // ComfyUI
    if lower.contains("comfyui") || lower.contains("comfy ui") {
        state.set_generator("ComfyUI", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: ComfyUI");
    }

    // NovelAI
    if lower.contains("novelai") || lower.contains("novel ai") {
        state.set_generator("NovelAI", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: NovelAI");
    }

    // InvokeAI
    if lower.contains("invokeai") || lower.contains("invoke ai") {
        state.set_generator("InvokeAI", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: InvokeAI");
    }

    // Ideogram
    if lower.contains("ideogram") {
        state.set_generator("Ideogram", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Ideogram");
    }

    // Recraft
    if lower.contains("recraft") {
        state.set_generator("Recraft", 3);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Recraft");
    }

    // Stability AI / Stable Diffusion (specificity 2 so NovelAI/ComfyUI/InvokeAI
    // win when a tool also tags the underlying Stable Diffusion model).
    if lower.contains("stability ai")
        || lower.contains("stability.ai")
        || lower.contains("stable diffusion")
        || lower.contains("stable-diffusion")
        || lower.contains("automatic1111")
    {
        state.set_generator("Stability AI / Stable Diffusion", 2);
        state.set_inferred_ai_generated();
        state.push_signal("Generator: Stability AI / Stable Diffusion");
    }
}

// ---------------------------------------------------------------------------
// Text matching helpers
// ---------------------------------------------------------------------------

fn looks_like_sd_parameters(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("steps:")
        && (lower.contains("sampler:")
            || lower.contains("cfg scale:")
            || lower.contains("seed:")
            || lower.contains("schedule type:")
            || lower.contains("model hash:"))
}

fn looks_like_comfyui_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with('{') && text.contains("\"class_type\"") && text.contains("\"inputs\"")
}

fn looks_like_comfyui_workflow(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with('{')
        && text.contains("\"nodes\"")
        && (text.contains("\"links\"") || text.contains("\"last_node_id\""))
}

/// Collapse a binary payload into lowercase printable ASCII separated by single
/// spaces so C2PA CBOR/JSON strings can be scanned safely and cheaply.
fn extract_printable_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().min(4096));
    let mut last_was_space = true;

    for &b in bytes {
        if (0x20..=0x7E).contains(&b) {
            out.push((b as char).to_ascii_lowercase());
            last_was_space = b == b' ';
        } else if !last_was_space {
            out.push(' ');
            last_was_space = true;
        }
    }

    out
}

/// True if `needle` appears in `haystack` at least once without being
/// immediately preceded by `forbidden_prefix`.
fn contains_without_prefix(haystack: &str, needle: &str, forbidden_prefix: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let has_forbidden = haystack[..idx].ends_with(forbidden_prefix);
        if !has_forbidden {
            return true;
        }
        start = idx + needle.len();
    }
    false
}

/// Match a word token without matching inside longer alphabetic words.
/// In raw CBOR C2PA payloads, back-to-back strings have a lowercase CBOR
/// length-prefix byte (`0x60..=0x77`) immediately before the string, so only
/// the trailing boundary is enforced when `in_c2pa` is true.
fn contains_word_like(haystack: &str, needle: &str, in_c2pa: bool) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let after_ok = bytes.get(end).is_none_or(|b| !b.is_ascii_alphabetic());
        let before_ok = in_c2pa || idx == 0 || !bytes[idx - 1].is_ascii_alphabetic();
        if before_ok && after_ok {
            return true;
        }
        start = idx + needle.len();
    }
    false
}

fn contains_flux_token(haystack: &str, in_c2pa: bool) -> bool {
    const EXCLUDED_PREFIXES: &[&str] = &["in", "re", "ef", "af", "con", "de", "super"];
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find("flux") {
        let idx = start + rel;
        let end = idx + 4;
        let after_ok = bytes.get(end).is_none_or(|b| !b.is_ascii_alphabetic());
        let excluded = EXCLUDED_PREFIXES
            .iter()
            .any(|p| haystack[..idx].ends_with(p));
        let before_ok = in_c2pa || idx == 0 || !bytes[idx - 1].is_ascii_alphabetic();
        if !excluded && before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// True if `"google"` appears outside `"google trust services"` (X.509 CA certs).
fn contains_google_non_ca(haystack: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find("google") {
        let idx = start + rel;
        if !haystack[idx..].starts_with("google trust services") {
            return true;
        }
        start = idx + "google".len();
    }
    false
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0u8; 4]); // dummy CRC
        out
    }

    fn build_png(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        // Minimal 13-byte IHDR
        bytes.extend_from_slice(&png_chunk(b"IHDR", &[0u8; 13]));
        for (kind, data) in chunks {
            bytes.extend_from_slice(&png_chunk(kind, data));
        }
        bytes.extend_from_slice(&png_chunk(b"IEND", &[]));
        bytes
    }

    fn png_text(keyword: &str, value: &str) -> Vec<u8> {
        let mut out = keyword.as_bytes().to_vec();
        out.push(0);
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn png_itxt(keyword: &str, compressed: bool, value: &str) -> Vec<u8> {
        let mut out = keyword.as_bytes().to_vec();
        out.push(0);
        out.push(u8::from(compressed));
        out.push(0); // compression method
        out.push(0); // empty language tag
        out.push(0); // empty translated keyword
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + payload.len());
        out.push(0xFF);
        out.push(marker);
        let len = (payload.len() + 2) as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn build_jpeg(segments: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = JPEG_SOI.to_vec();
        for (marker, payload) in segments {
            bytes.extend_from_slice(&jpeg_segment(*marker, payload));
        }
        bytes.extend_from_slice(&[0xFF, 0xD9]); // EOI
        bytes
    }

    fn build_webp(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (fourcc, data) in chunks {
            body.extend_from_slice(*fourcc);
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut bytes = Vec::with_capacity(12 + body.len());
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(&body);
        bytes
    }

    fn build_simple_tiff_le(entries: &[(u16, u16, &[u8])]) -> Vec<u8> {
        // Header (8) + count (2) + N * 12 + next IFD offset (4)
        let header_and_ifd = 8 + 2 + entries.len() * 12 + 4;
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());

        let mut extra = Vec::new();
        for &(tag, field_type, data) in entries {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&field_type.to_le_bytes());
            tiff.extend_from_slice(&(data.len() as u32).to_le_bytes());
            if data.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..data.len()].copy_from_slice(data);
                tiff.extend_from_slice(&inline);
            } else {
                let off = (header_and_ifd + extra.len()) as u32;
                tiff.extend_from_slice(&off.to_le_bytes());
                extra.extend_from_slice(data);
            }
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&extra);
        tiff
    }

    #[test]
    fn clean_png_reports_none() {
        let png = build_png(&[(b"IDAT", &[1, 2, 3, 4])]);
        let report = inspect(&png);
        assert_eq!(report, MetadataReport::default());
    }

    #[test]
    fn png_stable_diffusion_parameters_text() {
        let params = png_text(
            "parameters",
            "a cyberpunk skyline\nNegative prompt: blurry\nSteps: 28, Sampler: Euler a, CFG scale: 7, Seed: 42",
        );
        let png = build_png(&[(b"tEXt", &params)]);
        let report = inspect(&png);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("Stable Diffusion"));
        assert!(!report.has_c2pa);
        assert!(
            report
                .signals
                .iter()
                .any(|s| s.contains("Stable Diffusion parameters"))
        );
    }

    #[test]
    fn png_comfyui_prompt_and_workflow() {
        let prompt = png_text(
            "prompt",
            r#"{"1":{"inputs":{"seed":99},"class_type":"KSampler"}}"#,
        );
        let workflow = png_text("workflow", r#"{"nodes":[],"links":[],"last_node_id":5}"#);
        let png = build_png(&[(b"tEXt", &prompt), (b"tEXt", &workflow)]);
        let report = inspect(&png);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("ComfyUI"));
        assert!(!report.has_c2pa);
        assert_eq!(report.signals.len(), 2);
    }

    #[test]
    fn png_novelai_overrides_generic_sd_source() {
        let source = png_text("Source", "Stable Diffusion XL C1E1DE52");
        let software = png_text("Software", "NovelAI");
        let png = build_png(&[(b"tEXt", &source), (b"tEXt", &software)]);
        let report = inspect(&png);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("NovelAI"));
    }

    #[test]
    fn png_invokeai_and_midjourney() {
        let invoke = png_text("invokeai_metadata", r#"{"app_version":"4.0"}"#);
        let r1 = inspect(&build_png(&[(b"tEXt", &invoke)]));
        assert_eq!(r1.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(r1.generator.as_deref(), Some("InvokeAI"));

        let mj_desc = png_text(
            "Description",
            "neon alley --v 6.1 Job ID: 12345678-1234-1234-1234-1234567890ab",
        );
        let r2 = inspect(&build_png(&[(b"tEXt", &mj_desc)]));
        assert_eq!(r2.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(r2.generator.as_deref(), Some("Midjourney"));
    }

    #[test]
    fn png_itxt_xmp_composite_ai_edited_not_misclassified() {
        let xmp = r#"<x:xmpmeta><rdf:Description
            xmp:CreatorTool="Adobe Firefly"
            iptcExt:DigitalSourceType="http://cv.iptc.org/newscodes/digitalsourcetype/compositeWithTrainedAlgorithmicMedia"
        /></x:xmpmeta>"#;
        let itxt = png_itxt("XML:com.adobe.xmp", false, xmp);
        let png = build_png(&[(b"iTXt", &itxt)]);
        let report = inspect(&png);
        assert_eq!(report.verdict, ProvenanceVerdict::AiEdited);
        assert_eq!(report.generator.as_deref(), Some("Adobe Firefly"));
        assert!(!report.has_c2pa);
        assert!(
            report
                .signals
                .iter()
                .any(|s| s.contains("compositeWithTrainedAlgorithmicMedia"))
        );
        assert!(
            !report
                .signals
                .iter()
                .any(|s| s.ends_with(": trainedAlgorithmicMedia"))
        );
    }

    #[test]
    fn png_cabx_c2pa_with_cbor_generator_and_iptc() {
        // Simulate raw CBOR bytes where 0x64 ('d') precedes "Flux"
        let mut cabx = b"\x00\x00\x00\x40jumb\x00\x00\x00\x10jumdc2pa.actions".to_vec();
        cabx.extend_from_slice(
            b"\x78\x46http://cv.iptc.org/newscodes/digitalsourcetype/trainedAlgorithmicMedia",
        );
        cabx.extend_from_slice(b"\x64Flux\x00\xff");
        let png = build_png(&[(b"caBX", &cabx)]);
        let report = inspect(&png);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(
            report.generator.as_deref(),
            Some("Black Forest Labs / Flux")
        );
        assert!(report.signals.len() <= MAX_SIGNALS);
    }

    #[test]
    fn png_compressed_ztxt_and_itxt_skip_cleanly() {
        let mut ztxt = b"parameters\0\x00".to_vec();
        ztxt.extend_from_slice(&[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let itxt = png_itxt("XML:com.adobe.xmp", true, "not-actually-zlib");
        let png = build_png(&[(b"zTXt", &ztxt), (b"iTXt", &itxt)]);
        let report = inspect(&png);
        assert_eq!(report.verdict, ProvenanceVerdict::None);
        assert!(!report.has_c2pa);
    }

    #[test]
    fn jpeg_app1_xmp_and_app11_c2pa() {
        let mut app1 = XMP_HEADER.to_vec();
        app1.extend_from_slice(br#"<rdf:Description photoshop:Credit="Made with Google AI"/>"#);
        let app11 = b"JP\x00\x01\x00\x00\x00\x01\x00\x00\x00\x20jumbc2pa.actions http://cv.iptc.org/newscodes/digitalsourcetype/trainedAlgorithmicMedia";

        let jpeg = build_jpeg(&[(0xE1, &app1), (0xEB, app11)]);
        let report = inspect(&jpeg);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("Google AI"));
        assert!(report.signals.len() <= MAX_SIGNALS);
    }

    #[test]
    fn jpeg_exif_pixel_camera_not_false_positive() {
        let tiff = build_simple_tiff_le(&[
            (0x010F, 2, b"Google\0"),
            (0x0110, 2, b"Pixel 9 Pro\0"),
            (0x0131, 2, b"HDR+ 1.0\0"),
        ]);
        let mut app1 = EXIF_HEADER.to_vec();
        app1.extend_from_slice(&tiff);
        let jpeg = build_jpeg(&[(0xE1, &app1)]);
        let report = inspect(&jpeg);
        assert_eq!(report.verdict, ProvenanceVerdict::None);
        assert_eq!(report.generator, None);
        assert!(!report.has_c2pa);
        assert!(report.signals.is_empty());
    }

    #[test]
    fn jpeg_camera_capture_c2pa_google_stays_camera_capture() {
        let app11 = b"JP\x00\x01\x00\x00\x00\x01jumbc2pa Google http://cv.iptc.org/newscodes/digitalsourcetype/digitalCapture";
        let jpeg = build_jpeg(&[(0xEB, app11)]);
        let report = inspect(&jpeg);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::CameraCapture);
        assert_eq!(report.generator, None);
    }

    #[test]
    fn jpeg_exif_openai_software_tag() {
        let tiff = build_simple_tiff_le(&[(0x0131, 2, b"ChatGPT GPT Image\0")]);
        let mut app1 = EXIF_HEADER.to_vec();
        app1.extend_from_slice(&tiff);
        let jpeg = build_jpeg(&[(0xE1, &app1)]);
        let report = inspect(&jpeg);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("OpenAI"));
    }

    #[test]
    fn webp_xmp_and_c2pa_chunks() {
        let xmp = br#"<rdf:Description xmp:CreatorTool="Ideogram" iptcExt:DigitalSourceType="http://cv.iptc.org/newscodes/digitalsourcetype/trainedAlgorithmicData"/>"#;
        // Odd-length C2PA chunk to test RIFF even-byte padding.
        let c2pa = b"jumbc2pa.actions!";
        let webp = build_webp(&[(b"C2PA", c2pa), (b"XMP ", xmp)]);
        let report = inspect(&webp);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("Ideogram"));
        assert!(report.signals.len() <= MAX_SIGNALS);
    }

    #[test]
    fn webp_exif_and_recraft_algorithmic_media() {
        let xmp = br#"<rdf:Description xmp:CreatorTool="Recraft" iptcExt:DigitalSourceType="http://cv.iptc.org/newscodes/digitalsourcetype/algorithmicMedia"/>"#;
        let webp = build_webp(&[(b"XMP ", xmp)]);
        let report = inspect(&webp);
        assert!(!report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("Recraft"));
    }

    #[test]
    fn jpeg_multi_segment_app11_c2pa() {
        let seg1 = b"JP\x00\x01\x00\x00\x00\x01\x00\x00\x00\x20jumbc2pa.claim";
        let seg2 = b"JP\x00\x01\x00\x00\x00\x02OpenAI http://cv.iptc.org/newscodes/digitalsourcetype/trainedAlgorithmicMedia";
        let jpeg = build_jpeg(&[(0xEB, seg1), (0xEB, seg2)]);
        let report = inspect(&jpeg);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("OpenAI"));
    }

    #[test]
    fn jpeg_exif_unicode_user_comment_sd_parameters() {
        // Build TIFF with IFD0 -> ExifIFDPointer (0x8769) -> SubIFD -> UserComment (0x9286)
        let text = "a starry night\nSteps: 30, Sampler: DPM++ 2M, CFG scale: 6.5, Seed: 777";
        let mut user_comment = b"UNICODE\0".to_vec();
        for u in text.encode_utf16() {
            user_comment.extend_from_slice(&u.to_be_bytes());
        }

        // Layout:
        // 0..8: TIFF header (LE), IFD0 at 8
        // 8..26: IFD0 (1 entry: 0x8769 pointing to 26) + next=0
        // 26..44: SubIFD (1 entry: 0x9286 pointing to 44) + next=0
        // 44..: user_comment bytes
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x8769u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        // SubIFD
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x9286u16.to_le_bytes());
        tiff.extend_from_slice(&7u16.to_le_bytes()); // UNDEFINED
        tiff.extend_from_slice(&(user_comment.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&44u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&user_comment);

        let mut app1 = EXIF_HEADER.to_vec();
        app1.extend_from_slice(&tiff);
        let jpeg = build_jpeg(&[(0xE1, &app1)]);
        let report = inspect(&jpeg);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert_eq!(report.generator.as_deref(), Some("Stable Diffusion"));
        assert!(
            report
                .signals
                .iter()
                .any(|s| s == "Stable Diffusion parameters (EXIF)")
        );
    }

    #[test]
    fn webp_jumb_chunk_and_signal_cap() {
        let jumb = b"jumb urn:uuid:12345678-1234-1234-1234-1234567890ab c2pa.actions OpenAI Midjourney Ideogram Recraft NovelAI ComfyUI http://cv.iptc.org/newscodes/digitalsourcetype/trainedAlgorithmicMedia";
        let webp = build_webp(&[(b"JUMB", jumb)]);
        let report = inspect(&webp);
        assert!(report.has_c2pa);
        assert_eq!(report.verdict, ProvenanceVerdict::AiGenerated);
        assert!(report.signals.len() <= MAX_SIGNALS);
        // Verify deduplication
        let mut unique = report.signals.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), report.signals.len());
    }

    #[test]
    fn truncated_and_malformed_inputs_never_panic() {
        let cases: &[&[u8]] = &[
            b"",
            b"\x89",
            PNG_SIGNATURE,
            // PNG with u32::MAX chunk length
            b"\x89PNG\r\n\x1a\n\xff\xff\xff\xfftEXt",
            // PNG with truncated chunk
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x20tEXtabc",
            // JPEG with zero-length segment
            b"\xFF\xD8\xFF\xE1\x00\x00\xFF\xD9",
            // JPEG with huge length
            b"\xFF\xD8\xFF\xEB\xFF\xFFhello",
            // JPEG with fill bytes and EOF
            b"\xFF\xD8\xFF\xFF\xFF\xFF",
            // WebP truncated header
            b"RIFF\x04\x00\x00\x00WEB",
            // WebP with u32::MAX chunk size
            b"RIFF\x20\x00\x00\x00WEBPXMP \xFF\xFF\xFF\xFFabc",
            // WebP with odd chunk at EOF without pad byte
            b"RIFF\x10\x00\x00\x00WEBPXMP \x03\x00\x00\x00abc",
            // Malformed EXIF with self-referential TIFF ExifIFDPointer
            b"\xFF\xD8\xFF\xE1\x00\x22Exif\0\0II\x2a\x00\x08\x00\x00\x00\x01\x00\x69\x87\x04\x00\x01\x00\x00\x00\x08\x00\x00\x00\x00\x00\x00\x00",
        ];

        for &case in cases {
            let _ = inspect(case);
        }

        // Deterministic fuzz-like sweep across pseudo-random headers & payloads
        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let prefixes: &[&[u8]] = &[PNG_SIGNATURE, JPEG_SOI, b"RIFF\x00\x01\x00\x00WEBP", b""];
        for prefix in prefixes {
            for len in 0..128 {
                let mut buf = prefix.to_vec();
                for _ in 0..len {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    buf.push((seed >> 32) as u8);
                }
                let _ = inspect(&buf);
            }
        }
    }

    #[test]
    fn multibyte_and_invalid_utf8_before_tokens_never_panic() {
        // Multi-byte UTF-8 and invalid UTF-8 bytes straddling prefix lengths before
        // `flux` and `trainedAlgorithmicMedia` must never panic on char boundaries.
        let mut invalid_flux_text = b"Software\0".to_vec();
        invalid_flux_text.extend_from_slice(b"\xffflux");
        let png_invalid_flux = build_png(&[(b"tEXt", &invalid_flux_text)]);
        let report_invalid_flux = inspect(&png_invalid_flux);
        assert_eq!(report_invalid_flux.verdict, ProvenanceVerdict::AiGenerated);

        let emoji_flux = png_text("Software", "🤖flux");
        let png_emoji_flux = build_png(&[(b"tEXt", &emoji_flux)]);
        let report_emoji_flux = inspect(&png_emoji_flux);
        assert_eq!(report_emoji_flux.verdict, ProvenanceVerdict::AiGenerated);

        let emoji_iptc = png_itxt(
            "XML:com.adobe.xmp",
            false,
            "🤖aaaaaaaaaaatrainedAlgorithmicMedia",
        );
        let png_emoji_iptc = build_png(&[(b"iTXt", &emoji_iptc)]);
        let report_emoji_iptc = inspect(&png_emoji_iptc);
        assert_eq!(report_emoji_iptc.verdict, ProvenanceVerdict::AiGenerated);

        let mut invalid_iptc = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        invalid_iptc.extend_from_slice(b"\xff\xfeaaaaaaaaaaatrainedAlgorithmicMedia");
        let png_invalid_iptc = build_png(&[(b"iTXt", &invalid_iptc)]);
        let report_invalid_iptc = inspect(&png_invalid_iptc);
        assert_eq!(report_invalid_iptc.verdict, ProvenanceVerdict::AiGenerated);
    }
}
