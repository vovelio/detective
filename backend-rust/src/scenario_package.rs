//! Read a .detective package in memory. Never extract uploaded paths to disk.

use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
use image_webp::WebPDecoder;
use serde_json::Value;
use thiserror::Error;
use zip::{CompressionMethod, ZipArchive};

use crate::{
    protocol_v2::parse_unique_json,
    scenario_manifest::{ManifestError, validate_manifest},
};

pub const MAX_ZIP_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_UNPACKED_BYTES: u64 = 80 * 1024 * 1024;
pub const MAX_FILES: usize = 100;
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
const MAX_IMAGE_BYTES: usize = 128_000_000;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PackageError {
    #[error("invalid scenario package at {path}: {code}")]
    Invalid {
        path: &'static str,
        code: &'static str,
    },
    #[error(transparent)]
    Manifest(#[from] ManifestError),
}

const fn invalid(path: &'static str, code: &'static str) -> PackageError {
    PackageError::Invalid { path, code }
}

const INVALID_ZIP: PackageError = invalid("/", "INVALID_ZIP");
const UNSAFE_PATH: PackageError = invalid("/", "UNSAFE_OR_DUPLICATE_PATH");
const INVALID_IMAGE: PackageError = invalid("/assets", "INVALID_IMAGE");

/// Validate all members and return the server-only manifest. Call from a
/// bounded worker, never directly in an async request or room actor.
pub fn validate_package(data: &[u8]) -> Result<Value, PackageError> {
    if data.len() > MAX_ZIP_BYTES {
        return Err(invalid("/", "ZIP_TOO_LARGE"));
    }
    if !data.starts_with(b"PK\x03\x04") {
        return Err(INVALID_ZIP);
    }
    let mut archive = ZipArchive::new(Cursor::new(data)).map_err(|_| INVALID_ZIP)?;
    let members = index_members(&archive)?;

    // The central directory alone can hide an extra local member or describe
    // overlapping data. Validate both views before trusting any entry.
    archive
        .validate_header_consistency()
        .map_err(|_| INVALID_ZIP)?;
    validate_central_tail(data, &archive)?;

    let manifest = members
        .get("case.json")
        .ok_or(invalid("/case.json", "MISSING_MANIFEST"))?;
    let manifest_bytes = read_member(&mut archive, *manifest)?;
    let case = parse_manifest(&manifest_bytes)?;
    validate_manifest(&case)?;
    drop(manifest_bytes);

    let assets = case["assets"].as_array().expect("validated assets array");
    let missing_or_extra = invalid("/assets", "MISSING_OR_UNDECLARED_FILE");
    if members.len() != assets.len() + 1 {
        return Err(missing_or_extra);
    }
    for asset in assets {
        let path = asset["path"].as_str().expect("validated asset path");
        if !members.contains_key(path) {
            return Err(missing_or_extra);
        }
    }
    for asset in assets {
        let path = asset["path"].as_str().expect("validated asset path");
        let mime = asset["mime"].as_str().expect("validated asset MIME");
        let extension_mime = match path.rsplit_once('.').map(|(_, suffix)| suffix) {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            _ => return Err(invalid("/assets", "MIME_EXTENSION_MISMATCH")),
        };
        if extension_mime != mime {
            return Err(invalid("/assets", "MIME_EXTENSION_MISMATCH"));
        }
        let bytes = read_member(&mut archive, members[path])?;
        validate_image(&bytes, mime)?;
    }
    Ok(case)
}

#[derive(Clone, Copy)]
struct Member {
    index: usize,
    size: u64,
}

fn index_members(
    archive: &ZipArchive<Cursor<&[u8]>>,
) -> Result<HashMap<String, Member>, PackageError> {
    if archive.len() > MAX_FILES {
        return Err(invalid("/", "TOO_MANY_FILES"));
    }
    if archive.has_duplicate_names() {
        return Err(UNSAFE_PATH);
    }

    let mut declared_size: u64 = 0;
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(|_| INVALID_ZIP)?;
        declared_size = declared_size.saturating_add(entry.size());
        if declared_size > MAX_UNPACKED_BYTES {
            return Err(invalid("/", "UNPACKED_TOO_LARGE"));
        }
    }
    let mut members = HashMap::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(|_| INVALID_ZIP)?;
        let name = entry.name().map_err(|_| INVALID_ZIP)?;
        if !safe_path(&name)
            || entry.name_raw().contains(&0)
            || (name.is_ascii() && name.as_bytes() != entry.name_raw())
        {
            return Err(UNSAFE_PATH);
        }
        let mode_type = (entry.external_attributes() >> 16) & 0o170000;
        if !matches!(mode_type, 0 | 0o100000) || entry.is_dir() {
            return Err(invalid("/", "NON_REGULAR_FILE"));
        }
        if entry.encrypted()
            || !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(invalid("/", "UNSUPPORTED_ZIP_ENTRY"));
        }
        if members
            .insert(
                name.into_owned(),
                Member {
                    index,
                    size: entry.size(),
                },
            )
            .is_some()
        {
            return Err(UNSAFE_PATH);
        }
    }
    Ok(members)
}

fn safe_path(name: &str) -> bool {
    if name.contains(['\\', '\0']) {
        return false;
    }
    let mut parts = name.split('/');
    let normal = |part: &str| !matches!(part, "" | "." | "..");
    parts.next().is_some_and(normal) && parts.next().is_none_or(normal) && parts.next().is_none()
}

fn validate_central_tail(
    data: &[u8],
    archive: &ZipArchive<Cursor<&[u8]>>,
) -> Result<(), PackageError> {
    const CENTRAL_HEADER_BYTES: usize = 46;
    let boundary = if let Some(last) = archive.len().checked_sub(1) {
        let last = archive.by_index_data(last).map_err(|_| INVALID_ZIP)?;
        let start = usize::try_from(last.central_header_start()).map_err(|_| INVALID_ZIP)?;
        let header = data
            .get(start..)
            .and_then(|suffix| suffix.get(..CENTRAL_HEADER_BYTES))
            .ok_or(INVALID_ZIP)?;
        // The variable fields are filename, extra data and comment. The ZIP
        // reader uses the end-record count; verify it did not stop at another
        // central member, even when that member reuses an existing local header.
        let variable_bytes: usize = header[28..34]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| usize::from(u16::from_le_bytes(*pair)))
            .sum();
        start + CENTRAL_HEADER_BYTES + variable_bytes
    } else {
        usize::try_from(archive.central_directory_start()).map_err(|_| INVALID_ZIP)?
    };
    let following = data.get(boundary..).ok_or(INVALID_ZIP)?;
    if following.starts_with(b"PK\x01\x02") {
        return Err(INVALID_ZIP);
    }
    Ok(())
}

fn read_member(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    member: Member,
) -> Result<Vec<u8>, PackageError> {
    let file = archive.by_index(member.index).map_err(|_| INVALID_ZIP)?;
    let mut bytes = Vec::new();
    // Always read through EOF so ZIP CRC checks run. The extra byte detects
    // a compressed stream that exceeds its already budgeted declaration.
    let limit = member.size + 1;
    bytes
        .try_reserve_exact(usize::try_from(limit).map_err(|_| INVALID_ZIP)?)
        .map_err(|_| INVALID_ZIP)?;
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID_ZIP)?;
    if bytes.len() as u64 != member.size {
        return Err(INVALID_ZIP);
    }
    Ok(bytes)
}

fn parse_manifest(bytes: &[u8]) -> Result<Value, PackageError> {
    if std::str::from_utf8(bytes).is_err() {
        return Err(invalid("/case.json", "INVALID_JSON"));
    }
    parse_unique_json(bytes).map_err(|error| {
        let diagnostic = error.to_string();
        let code = if diagnostic.starts_with("repeated JSON key") {
            "DUPLICATE_JSON_KEY"
        } else if nonfinite_constant(bytes, &error, &diagnostic) {
            "INVALID_JSON_CONSTANT"
        } else {
            "INVALID_JSON"
        };
        invalid("/case.json", code)
    })
}

fn nonfinite_constant(bytes: &[u8], error: &serde_json::Error, diagnostic: &str) -> bool {
    let Some(line) = error.line().checked_sub(1) else {
        return false;
    };
    let Some(column) = error.column().checked_sub(1) else {
        return false;
    };
    let Some(line) = bytes.split(|byte| *byte == b'\n').nth(line) else {
        return false;
    };
    let Some(token) = line.get(column..) else {
        return false;
    };
    (diagnostic.starts_with("expected value")
        && (token.starts_with(b"NaN") || token.starts_with(b"Infinity")))
        || (diagnostic.starts_with("invalid number")
            && token.starts_with(b"Infinity")
            && column > 0
            && line[column - 1] == b'-')
}

fn validate_image(bytes: &[u8], mime: &str) -> Result<(), PackageError> {
    match mime {
        "image/png" => {
            let decoder = png::Decoder::new_with_limits(
                Cursor::new(bytes),
                png::Limits {
                    bytes: MAX_IMAGE_BYTES,
                },
            );
            let mut reader = decoder.read_info().map_err(|_| INVALID_IMAGE)?;
            let info = reader.info();
            check_dimensions((info.width, info.height))?;
            // In APNG a separate default image is a displayed frame in Pillow.
            if info
                .animation_control
                .is_some_and(|animation| animation.num_frames != 1 || info.frame_control.is_none())
            {
                return Err(INVALID_IMAGE);
            }
            let mut pixels = image_buffer(reader.output_buffer_size())?;
            reader.next_frame(&mut pixels).map_err(|_| INVALID_IMAGE)?;
            reader.finish().map_err(|_| INVALID_IMAGE)
        }
        "image/jpeg" => {
            if !jpeg_has_end_marker(bytes) {
                return Err(INVALID_IMAGE);
            }
            let mut decoder = JpegDecoder::new(Cursor::new(bytes)).map_err(|_| INVALID_IMAGE)?;
            check_dimensions(decoder.dimensions())?;
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(MAX_IMAGE_BYTES as u64);
            decoder.set_limits(limits).map_err(|_| INVALID_IMAGE)?;
            let mut pixels = image_buffer(decoder.total_bytes().try_into().ok())?;
            decoder.read_image(&mut pixels).map_err(|_| INVALID_IMAGE)
        }
        "image/webp" => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(|_| INVALID_IMAGE)?;
            check_dimensions(decoder.dimensions())?;
            if decoder.is_animated() && decoder.num_frames() != 1 {
                return Err(INVALID_IMAGE);
            }
            decoder.set_memory_limit(MAX_IMAGE_BYTES);
            let mut pixels = image_buffer(decoder.output_buffer_size())?;
            decoder.read_image(&mut pixels).map_err(|_| INVALID_IMAGE)
        }
        _ => Err(INVALID_IMAGE),
    }
}

/// The JPEG decoder can accept a truncated stream with no end marker.
/// Count only real markers, excluding stuffed bytes and metadata payloads.
fn jpeg_has_end_marker(bytes: &[u8]) -> bool {
    let Some(mut tail) = bytes.strip_prefix(b"\xff\xd8") else {
        return false;
    };
    let mut in_scan = false;
    let mut seen_scan = false;
    loop {
        if in_scan {
            let Some(index) = tail.iter().position(|byte| *byte == 0xff) else {
                return false;
            };
            tail = &tail[index..];
        }
        let fill_bytes = tail.iter().take_while(|byte| **byte == 0xff).count();
        if fill_bytes == 0 {
            return false;
        }
        let Some((&kind, rest)) = tail[fill_bytes..].split_first() else {
            return false;
        };
        tail = rest;
        match kind {
            // Stuffed bytes and restart markers do not end an entropy scan.
            0x00 | 0xd0..=0xd7 if in_scan => (),
            0xd9 => return seen_scan,
            0x00 | 0xd0..=0xd8 => return false,
            0x01 => (),
            _ => {
                let Some(length) = tail
                    .first_chunk::<2>()
                    .map(|pair| u16::from_be_bytes(*pair))
                else {
                    return false;
                };
                let Some(after_segment) = tail.get(usize::from(length)..).filter(|_| length >= 2)
                else {
                    return false;
                };
                in_scan = kind == 0xda || (in_scan && kind == 0xdc);
                seen_scan |= kind == 0xda;
                tail = after_segment;
            }
        }
    }
}

fn check_dimensions((width, height): (u32, u32)) -> Result<(), PackageError> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
        return Err(INVALID_IMAGE);
    }
    Ok(())
}

fn image_buffer(size: Option<usize>) -> Result<Vec<u8>, PackageError> {
    let size = size
        .filter(|size| *size > 0 && *size <= MAX_IMAGE_BYTES)
        .ok_or(INVALID_IMAGE)?;
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(size).map_err(|_| INVALID_IMAGE)?;
    buffer.resize(size, 0);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    use image_webp::{ColorType, WebPEncoder};
    use serde_json::json;
    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    const DEMO_PACKAGE: &[u8] = include_bytes!("../../docs/examples/demo-case.detective");
    const DEMO_MANIFEST: &[u8] = include_bytes!("../../docs/examples/demo-case.json");

    fn zip_with_members(members: &[(&str, &[u8])], compression: CompressionMethod) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(compression);
        for (name, content) in members {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn package_with_image(path: &str, mime: &str, bytes: &[u8]) -> Vec<u8> {
        let mut case: Value = serde_json::from_slice(DEMO_MANIFEST).unwrap();
        case["assets"] = json!([{
            "id": "test-asset", "path": path, "mime": mime, "alt": "Example"
        }]);
        case["start_card"]["blocks"][0] =
            json!({"type":"image", "asset_id":"test-asset", "caption":"Example"});
        let manifest = serde_json::to_vec(&case).unwrap();
        zip_with_members(
            &[("case.json", &manifest), (path, bytes)],
            CompressionMethod::Deflated,
        )
    }

    fn png_bytes(frames: Option<u32>) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
        if let Some(frames) = frames {
            encoder.set_animated(frames, 0).unwrap();
        }
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        for frame in 0..frames.unwrap_or(1) {
            writer.write_image_data(&[frame as u8; 12]).unwrap();
        }
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn accepts_demo_and_stored_members() {
        let expected: Value = serde_json::from_slice(DEMO_MANIFEST).unwrap();
        assert_eq!(validate_package(DEMO_PACKAGE), Ok(expected.clone()));
        let stored = zip_with_members(&[("case.json", DEMO_MANIFEST)], CompressionMethod::Stored);
        assert_eq!(validate_package(&stored), Ok(expected));
    }

    #[test]
    fn rejects_unsafe_duplicate_nonregular_and_hidden_members() {
        let unsafe_archive = zip_with_members(
            &[("case.json", DEMO_MANIFEST), ("../PRIVATE", b"bad")],
            CompressionMethod::Stored,
        );
        assert_eq!(validate_package(&unsafe_archive), Err(UNSAFE_PATH));
        assert!(!format!("{:?}", validate_package(&unsafe_archive)).contains("PRIVATE"));

        let mut duplicate = zip_with_members(
            &[("case.json", DEMO_MANIFEST), ("case.jsox", b"bad")],
            CompressionMethod::Stored,
        );
        let indexes: Vec<_> = duplicate
            .windows(9)
            .enumerate()
            .filter_map(|(index, bytes)| (bytes == b"case.jsox").then_some(index))
            .collect();
        assert_eq!(indexes.len(), 2);
        for index in indexes {
            duplicate[index + 8] = b'n';
        }
        assert_eq!(validate_package(&duplicate), Err(UNSAFE_PATH));

        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("case.json", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(DEMO_MANIFEST).unwrap();
        writer
            .add_symlink("assets/link", "case.json", SimpleFileOptions::default())
            .unwrap();
        let symlink = writer.finish().unwrap().into_inner();
        assert_eq!(
            validate_package(&symlink),
            Err(invalid("/", "NON_REGULAR_FILE"))
        );

        let mut hidden = zip_with_members(
            &[("case.json", DEMO_MANIFEST), ("not-listed", b"bad")],
            CompressionMethod::Stored,
        );
        let central: Vec<_> = hidden
            .windows(4)
            .enumerate()
            .filter_map(|(index, bytes)| (bytes == b"PK\x01\x02").then_some(index))
            .collect();
        let footer = hidden
            .windows(4)
            .rposition(|bytes| bytes == b"PK\x05\x06")
            .unwrap();
        assert_eq!(central.len(), 2);
        hidden.drain(central[1]..footer);
        let footer = central[1];
        hidden[footer + 8..footer + 10].copy_from_slice(&1_u16.to_le_bytes());
        hidden[footer + 10..footer + 12].copy_from_slice(&1_u16.to_le_bytes());
        hidden[footer + 12..footer + 16]
            .copy_from_slice(&((footer - central[0]) as u32).to_le_bytes());
        assert_eq!(validate_package(&hidden), Err(INVALID_ZIP));

        let mut hidden_central =
            zip_with_members(&[("case.json", DEMO_MANIFEST)], CompressionMethod::Stored);
        let central = hidden_central
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        let footer = hidden_central
            .windows(4)
            .rposition(|bytes| bytes == b"PK\x05\x06")
            .unwrap();
        let second_central_header = hidden_central[central..footer].to_vec();
        let header_len = second_central_header.len();
        hidden_central.splice(footer..footer, second_central_header);
        let footer = footer + header_len;
        hidden_central[footer + 12..footer + 16]
            .copy_from_slice(&((header_len * 2) as u32).to_le_bytes());
        // The entry count remains 1. The second header reuses the already
        // accounted local data and would otherwise be invisible.
        assert_eq!(validate_package(&hidden_central), Err(INVALID_ZIP));
    }

    #[test]
    fn checks_count_size_manifest_and_exact_asset_membership() {
        let oversized = vec![0_u8; MAX_ZIP_BYTES + 1];
        assert_eq!(
            validate_package(&oversized),
            Err(invalid("/", "ZIP_TOO_LARGE"))
        );

        let names: Vec<_> = (0..=MAX_FILES)
            .map(|index| format!("file-{index}"))
            .collect();
        let entries: Vec<_> = names.iter().map(|name| (name.as_str(), &b""[..])).collect();
        let too_many = zip_with_members(&entries, CompressionMethod::Stored);
        assert_eq!(
            validate_package(&too_many),
            Err(invalid("/", "TOO_MANY_FILES"))
        );

        let no_case = zip_with_members(&[("wrong.json", DEMO_MANIFEST)], CompressionMethod::Stored);
        assert_eq!(
            validate_package(&no_case),
            Err(invalid("/case.json", "MISSING_MANIFEST"))
        );

        let mut bomb = zip_with_members(&[("case.json", DEMO_MANIFEST)], CompressionMethod::Stored);
        let central = bomb
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        bomb[central + 24..central + 28]
            .copy_from_slice(&((MAX_UNPACKED_BYTES + 1) as u32).to_le_bytes());
        assert_eq!(
            validate_package(&bomb),
            Err(invalid("/", "UNPACKED_TOO_LARGE"))
        );

        let extra = zip_with_members(
            &[
                ("case.json", DEMO_MANIFEST),
                ("assets/undeclared.png", b"no"),
            ],
            CompressionMethod::Stored,
        );
        assert_eq!(
            validate_package(&extra),
            Err(invalid("/assets", "MISSING_OR_UNDECLARED_FILE"))
        );
    }

    #[test]
    fn rejects_non_utf8_duplicate_constants_and_corrupt_zip_member() {
        for (manifest, code) in [
            (&b"{\xff}"[..], "INVALID_JSON"),
            (
                &br#"{"play_cards":{"a": 1, "\u0061": 2}}"#[..],
                "DUPLICATE_JSON_KEY",
            ),
            (&br#"{"bad": NaN}"#[..], "INVALID_JSON_CONSTANT"),
            (&br#"{"bad": Infinity}"#[..], "INVALID_JSON_CONSTANT"),
            (&br#"{"bad": -Infinity}"#[..], "INVALID_JSON_CONSTANT"),
        ] {
            let archive = zip_with_members(&[("case.json", manifest)], CompressionMethod::Stored);
            assert_eq!(validate_package(&archive), Err(invalid("/case.json", code)));
        }

        let mut corrupt =
            zip_with_members(&[("case.json", DEMO_MANIFEST)], CompressionMethod::Stored);
        let payload = corrupt
            .windows(DEMO_MANIFEST.len())
            .position(|bytes| bytes == DEMO_MANIFEST)
            .unwrap();
        corrupt[payload] ^= 1;
        assert_eq!(validate_package(&corrupt), Err(INVALID_ZIP));

        let mut small_declared =
            zip_with_members(&[("case.json", DEMO_MANIFEST)], CompressionMethod::Deflated);
        let central = small_declared
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        small_declared[22..26].copy_from_slice(&1_u32.to_le_bytes());
        small_declared[central + 24..central + 28].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(validate_package(&small_declared), Err(INVALID_ZIP));
    }

    #[test]
    fn loads_all_three_allowed_image_formats_and_rejects_bad_media() {
        let png = png_bytes(None);
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode(&[42; 12], 2, 2, ExtendedColorType::Rgb8)
            .unwrap();
        let mut webp = Vec::new();
        WebPEncoder::new(&mut webp)
            .encode(&[42; 12], 2, 2, ColorType::Rgb8)
            .unwrap();
        for (path, mime, bytes) in [
            ("assets/image.png", "image/png", &png),
            ("assets/image.jpg", "image/jpeg", &jpeg),
            ("assets/image.webp", "image/webp", &webp),
        ] {
            assert!(validate_package(&package_with_image(path, mime, bytes)).is_ok());
            assert_eq!(
                validate_package(&package_with_image(path, mime, b"bad image")),
                Err(INVALID_IMAGE)
            );
        }
        assert_eq!(
            validate_package(&package_with_image("assets/image.png", "image/jpeg", &jpeg)),
            Err(invalid("/assets", "MIME_EXTENSION_MISMATCH"))
        );
        assert_eq!(
            validate_package(&package_with_image("assets/image.png", "image/png", &jpeg)),
            Err(INVALID_IMAGE)
        );
        assert_eq!(
            validate_package(&package_with_image(
                "assets/image.jpg",
                "image/jpeg",
                &jpeg[..jpeg.len() - 2],
            )),
            Err(INVALID_IMAGE)
        );
        let mut truncated_png = png;
        truncated_png.truncate(truncated_png.len() - 8);
        assert_eq!(
            validate_package(&package_with_image(
                "assets/image.png",
                "image/png",
                &truncated_png
            )),
            Err(INVALID_IMAGE)
        );
        assert!(
            validate_package(&package_with_image(
                "assets/image.png",
                "image/png",
                &png_bytes(Some(1))
            ))
            .is_ok()
        );
        assert_eq!(
            validate_package(&package_with_image(
                "assets/image.png",
                "image/png",
                &png_bytes(Some(2))
            )),
            Err(INVALID_IMAGE)
        );
        assert_eq!(check_dimensions((4000, 4001)), Err(INVALID_IMAGE));
        assert_eq!(check_dimensions((4000, 4000)), Ok(()));
    }
}
