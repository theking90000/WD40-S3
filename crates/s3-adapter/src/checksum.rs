//! Checksum calculation and validation shared by S3 write requests and listings.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use s3s::{
    S3Request, S3Result,
    checksum::ChecksumHasher,
    dto::{Checksum, ChecksumAlgorithm, Part},
};

// Algorithm, HTTP header and decoded digest length. No per-checksum allocation.
const CHECKSUM_FIELDS: [(&str, &str, usize); 10] = [
    ("CRC32", "x-amz-checksum-crc32", 4),
    ("CRC32C", "x-amz-checksum-crc32c", 4),
    ("CRC64NVME", "x-amz-checksum-crc64nvme", 8),
    ("MD5", "x-amz-checksum-md5", 16),
    ("SHA1", "x-amz-checksum-sha1", 20),
    ("SHA256", "x-amz-checksum-sha256", 32),
    ("SHA512", "x-amz-checksum-sha512", 64),
    ("XXHASH64", "x-amz-checksum-xxhash64", 8),
    ("XXHASH3", "x-amz-checksum-xxhash3", 8),
    ("XXHASH128", "x-amz-checksum-xxhash128", 16),
];

fn calculated_checksums(checksum: &Checksum) -> [Option<&str>; 10] {
    [
        checksum.checksum_crc32.as_deref(),
        checksum.checksum_crc32c.as_deref(),
        checksum.checksum_crc64nvme.as_deref(),
        checksum.checksum_md5.as_deref(),
        checksum.checksum_sha1.as_deref(),
        checksum.checksum_sha256.as_deref(),
        checksum.checksum_sha512.as_deref(),
        checksum.checksum_xxhash64.as_deref(),
        checksum.checksum_xxhash3.as_deref(),
        checksum.checksum_xxhash128.as_deref(),
    ]
}

fn checksum_header(name: &str) -> Option<&'static str> {
    CHECKSUM_FIELDS
        .iter()
        .find_map(|(_, header, _)| name.eq_ignore_ascii_case(header).then_some(*header))
}

pub(super) fn enable_checksum(hasher: &mut ChecksumHasher, algorithm: &str) -> S3Result<()> {
    match algorithm {
        "CRC32" => hasher.crc32 = Some(Default::default()),
        "CRC32C" => hasher.crc32c = Some(Default::default()),
        "CRC64NVME" => hasher.crc64nvme = Some(Default::default()),
        "MD5" => hasher.md5 = Some(Default::default()),
        "SHA1" => hasher.sha1 = Some(Default::default()),
        "SHA256" => hasher.sha256 = Some(Default::default()),
        "SHA512" => hasher.sha512 = Some(Default::default()),
        "XXHASH64" => hasher.xxhash64 = Some(Default::default()),
        "XXHASH3" => hasher.xxhash3 = Some(Default::default()),
        "XXHASH128" => hasher.xxhash128 = Some(Default::default()),
        _ => {
            return Err(s3s::s3_error!(
                NotImplemented,
                "unsupported checksum algorithm"
            ));
        }
    }

    Ok(())
}

pub(super) fn validate_digest(value: &str, length: usize) -> S3Result<()> {
    let mut digest = [0_u8; 64];
    let decoded_length = STANDARD
        .decode_slice(value, &mut digest)
        .map_err(|error| s3s::s3_error!(error, InvalidDigest))?;
    if decoded_length != length {
        return Err(s3s::s3_error!(InvalidDigest, "invalid checksum length"));
    }
    Ok(())
}

pub(super) fn prepare_checksums<T>(
    req: &S3Request<T>,
    algorithm: Option<&str>,
    expected_values: [Option<&str>; 10],
    content_md5: Option<&str>,
) -> S3Result<(ChecksumHasher, Vec<&'static str>)> {
    let mut trailer_names = Vec::new();

    for value in req.headers.get_all("x-amz-trailer").iter() {
        let value = value
            .to_str()
            .map_err(|error| s3s::s3_error!(error, InvalidArgument))?;

        for name in value.split(',') {
            let name = checksum_header(name.trim())
                .ok_or_else(|| s3s::s3_error!(NotImplemented, "unsupported trailer: {name}"))?;

            if trailer_names.contains(&name) {
                return Err(s3s::s3_error!(
                    InvalidRequest,
                    "duplicate trailer declaration"
                ));
            }

            trailer_names.push(name);
        }
    }

    if !trailer_names.is_empty() && req.trailing_headers.is_none() {
        return Err(s3s::s3_error!(
            InvalidRequest,
            "checksum trailers require a verified trailer stream"
        ));
    }

    let mut known_algorithm = algorithm.is_none();
    let mut hasher = ChecksumHasher::default();

    for ((name, header, length), expected) in CHECKSUM_FIELDS.into_iter().zip(expected_values) {
        let declared = trailer_names.contains(&header);

        if algorithm == Some(name) {
            known_algorithm = true;

            if expected.is_none() && !declared {
                return Err(s3s::s3_error!(
                    InvalidRequest,
                    "missing checksum for requested algorithm"
                ));
            }
        }

        if let Some(value) = expected {
            validate_digest(value, length)?;
        }

        if expected.is_some() || declared {
            enable_checksum(&mut hasher, name)?;
        }
    }

    if !known_algorithm {
        return Err(s3s::s3_error!(
            NotImplemented,
            "unsupported checksum algorithm"
        ));
    }

    if let Some(value) = content_md5 {
        validate_digest(value, 16)?;
        if hasher.md5.is_none() {
            hasher.md5 = Some(Default::default());
        }
    }

    Ok((hasher, trailer_names))
}

fn verify_digest(expected: &str, actual: Option<&str>) -> S3Result<()> {
    if actual != Some(expected) {
        return Err(s3s::s3_error!(BadDigest, "checksum does not match body"));
    }
    Ok(())
}

pub(super) fn verify_checksums<T>(
    req: &S3Request<T>,
    hasher: ChecksumHasher,
    trailer_names: &[&str],
    expected_values: [Option<&str>; 10],
    content_md5: Option<&str>,
) -> S3Result<Checksum> {
    let mut actual = hasher.finalize();
    let trailers = req
        .trailing_headers
        .as_ref()
        .and_then(|handle| handle.take());

    for name in trailer_names {
        if trailers
            .as_ref()
            .is_none_or(|headers| !headers.contains_key(*name))
        {
            return Err(s3s::s3_error!(
                IncompleteBody,
                "missing checksum trailer: {name}"
            ));
        }
    }

    if let Some(headers) = &trailers {
        for name in headers.keys() {
            if name.as_str().starts_with("x-amz-checksum-")
                && !trailer_names.contains(&name.as_str())
            {
                return Err(s3s::s3_error!(
                    InvalidRequest,
                    "undeclared checksum trailer"
                ));
            }
        }
    }

    let explicit_md5 = expected_values.into_iter().nth(3).flatten().is_some();
    let actual_values = calculated_checksums(&actual);

    for ((_, header, length), (expected, calculated)) in CHECKSUM_FIELDS
        .into_iter()
        .zip(expected_values.into_iter().zip(actual_values))
    {
        if let Some(expected) = expected {
            verify_digest(expected, calculated)?;
        }

        let Some(headers) = &trailers else {
            continue;
        };
        let all_values = headers.get_all(header);
        let mut values = all_values.iter();
        let Some(value) = values.next() else {
            continue;
        };

        if values.next().is_some() {
            return Err(s3s::s3_error!(InvalidRequest, "duplicate checksum trailer"));
        }

        let value = value
            .to_str()
            .map_err(|error| s3s::s3_error!(error, InvalidDigest))?;

        validate_digest(value, length)?;
        verify_digest(value, calculated)?;
    }

    if let Some(expected) = content_md5 {
        verify_digest(expected, actual.checksum_md5.as_deref())?;
        if !explicit_md5 && !trailer_names.contains(&"x-amz-checksum-md5") {
            actual.checksum_md5 = None;
        }
    }

    Ok(actual)
}

pub(super) fn checksum_field(
    algorithm: &ChecksumAlgorithm,
) -> S3Result<(usize, &'static str, usize)> {
    CHECKSUM_FIELDS
        .iter()
        .enumerate()
        .find(|(_, (name, _, _))| *name == algorithm.as_str())
        .map(|(index, (_, header, length))| (index, *header, *length))
        .ok_or_else(|| s3s::s3_error!(InternalError, "invalid stored checksum algorithm"))
}

pub(super) fn checksum_bytes(
    checksum: &Checksum,
    algorithm: &ChecksumAlgorithm,
) -> S3Result<Vec<u8>> {
    let (index, _, length) = checksum_field(algorithm)?;
    let value = calculated_checksums(checksum)[index]
        .ok_or_else(|| s3s::s3_error!(InternalError, "missing computed multipart checksum"))?;
    let bytes = STANDARD.decode(value).map_err(|error| {
        s3s::s3_error!(error, InternalError, "invalid computed multipart checksum")
    })?;
    if bytes.len() != length {
        return Err(s3s::s3_error!(
            InternalError,
            "invalid computed multipart checksum length"
        ));
    }
    Ok(bytes)
}

pub(super) fn set_part_checksum(
    part: &mut Part,
    algorithm: &ChecksumAlgorithm,
    bytes: &[u8],
) -> S3Result<()> {
    let (_, _, length) = checksum_field(algorithm)?;
    if bytes.len() != length {
        return Err(s3s::s3_error!(
            InternalError,
            "invalid stored part checksum length"
        ));
    }
    let target = match algorithm.as_str() {
        "CRC32" => &mut part.checksum_crc32,
        "CRC32C" => &mut part.checksum_crc32c,
        "CRC64NVME" => &mut part.checksum_crc64nvme,
        "MD5" => &mut part.checksum_md5,
        "SHA1" => &mut part.checksum_sha1,
        "SHA256" => &mut part.checksum_sha256,
        "SHA512" => &mut part.checksum_sha512,
        "XXHASH64" => &mut part.checksum_xxhash64,
        "XXHASH3" => &mut part.checksum_xxhash3,
        "XXHASH128" => &mut part.checksum_xxhash128,
        _ => {
            return Err(s3s::s3_error!(
                InternalError,
                "invalid stored checksum algorithm"
            ));
        }
    };
    *target = Some(STANDARD.encode(bytes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_check_vectors_survive_raw_storage_and_listing_encoding() -> S3Result<()> {
        for (name, bytes) in [
            ("CRC32", vec![0xcb, 0xf4, 0x39, 0x26]),
            ("CRC32C", vec![0xe3, 0x06, 0x92, 0x83]),
            (
                "CRC64NVME",
                vec![0xae, 0x8b, 0x14, 0x86, 0x0a, 0x79, 0x98, 0x88],
            ),
        ] {
            let algorithm = ChecksumAlgorithm::from_static(name);
            let mut hasher = ChecksumHasher::default();
            enable_checksum(&mut hasher, name)?;
            hasher.update(b"1234");
            hasher.update(b"56789");
            let checksum = hasher.finalize();
            assert_eq!(checksum_bytes(&checksum, &algorithm)?, bytes);
            let mut part = Part::default();
            set_part_checksum(&mut part, &algorithm, &bytes)?;
            let listed = match name {
                "CRC32" => part.checksum_crc32,
                "CRC32C" => part.checksum_crc32c,
                _ => part.checksum_crc64nvme,
            };
            assert_eq!(listed, Some(STANDARD.encode(bytes)));
        }
        Ok(())
    }

    #[test]
    fn all_algorithms_have_a_listing_field_and_reject_invalid_stored_lengths() -> S3Result<()> {
        for (name, _, length) in CHECKSUM_FIELDS {
            let algorithm = ChecksumAlgorithm::from_static(name);
            let mut hasher = ChecksumHasher::default();
            enable_checksum(&mut hasher, name)?;
            hasher.update(b"abc");
            let checksum = hasher.finalize();
            let bytes = checksum_bytes(&checksum, &algorithm)?;
            assert_eq!(bytes.len(), length);
            let mut part = Part::default();
            set_part_checksum(&mut part, &algorithm, &bytes)?;
            let values = [
                part.checksum_crc32,
                part.checksum_crc32c,
                part.checksum_crc64nvme,
                part.checksum_md5,
                part.checksum_sha1,
                part.checksum_sha256,
                part.checksum_sha512,
                part.checksum_xxhash64,
                part.checksum_xxhash3,
                part.checksum_xxhash128,
            ];
            let (index, _, _) = checksum_field(&algorithm)?;
            assert_eq!(
                values[index].as_deref(),
                calculated_checksums(&checksum)[index]
            );
            assert_eq!(values.iter().filter(|value| value.is_some()).count(), 1);
            assert_eq!(
                set_part_checksum(&mut Part::default(), &algorithm, &bytes[..length - 1])
                    .unwrap_err()
                    .code(),
                &s3s::S3ErrorCode::InternalError
            );
        }
        Ok(())
    }
}
