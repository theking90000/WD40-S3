//! Checksum calculation and validation shared by S3 write requests and listings.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use s3s::{
    S3Request, S3Result,
    checksum::ChecksumHasher,
    dto::{Checksum, ChecksumAlgorithm, ChecksumType, Part},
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

/// Decodes a client-supplied checksum. Stored values are validated separately.
pub(crate) fn decode_checksum(value: &str, algorithm: &ChecksumAlgorithm) -> S3Result<Vec<u8>> {
    let (_, _, length) = checksum_field(algorithm)?;
    validate_digest(value, length)?;
    STANDARD
        .decode(value)
        .map_err(|error| s3s::s3_error!(error, InvalidDigest))
}

pub(crate) fn checksum_output(algorithm: &ChecksumAlgorithm, value: &str) -> S3Result<Checksum> {
    let mut checksum = Checksum::default();
    let field = match algorithm.as_str() {
        "CRC32" => &mut checksum.checksum_crc32,
        "CRC32C" => &mut checksum.checksum_crc32c,
        "CRC64NVME" => &mut checksum.checksum_crc64nvme,
        "MD5" => &mut checksum.checksum_md5,
        "SHA1" => &mut checksum.checksum_sha1,
        "SHA256" => &mut checksum.checksum_sha256,
        "SHA512" => &mut checksum.checksum_sha512,
        "XXHASH64" => &mut checksum.checksum_xxhash64,
        "XXHASH3" => &mut checksum.checksum_xxhash3,
        "XXHASH128" => &mut checksum.checksum_xxhash128,
        _ => {
            return Err(s3s::s3_error!(
                InternalError,
                "invalid stored checksum algorithm"
            ));
        }
    };
    *field = Some(value.to_owned());
    Ok(checksum)
}

/// Combines verified raw part checksums in their final order. No blob is read.
pub(crate) fn complete_checksum<'a>(
    configuration: &crate::metadata::MultipartChecksum,
    parts: impl IntoIterator<Item = (&'a [u8], u64)>,
) -> S3Result<String> {
    let (_, _, length) = checksum_field(&configuration.algorithm)?;
    let mut count = 0_usize;
    match configuration.checksum_type.as_str() {
        ChecksumType::COMPOSITE => {
            if configuration.algorithm.as_str() == ChecksumAlgorithm::CRC64NVME {
                return Err(s3s::s3_error!(
                    InternalError,
                    "CRC64NVME cannot use a composite checksum"
                ));
            }
            let mut hasher = ChecksumHasher::default();
            enable_checksum(&mut hasher, configuration.algorithm.as_str())?;
            for (checksum, _) in parts {
                if checksum.len() != length {
                    return Err(s3s::s3_error!(
                        InternalError,
                        "invalid stored part checksum length"
                    ));
                }
                count += 1;
                hasher.update(checksum);
            }
            if !(1..=10_000).contains(&count) {
                return Err(s3s::s3_error!(InternalError, "invalid checksum part count"));
            }
            let actual = hasher.finalize();
            let (index, _, _) = checksum_field(&configuration.algorithm)?;
            let value = calculated_checksums(&actual)[index].ok_or_else(|| {
                s3s::s3_error!(InternalError, "missing computed composite checksum")
            })?;
            Ok(format!("{value}-{count}"))
        }
        ChecksumType::FULL_OBJECT => {
            let algorithm = match configuration.algorithm.as_str() {
                ChecksumAlgorithm::CRC32 => crc_fast::CrcAlgorithm::Crc32IsoHdlc,
                ChecksumAlgorithm::CRC32C => crc_fast::CrcAlgorithm::Crc32Iscsi,
                ChecksumAlgorithm::CRC64NVME => crc_fast::CrcAlgorithm::Crc64Nvme,
                _ => {
                    return Err(s3s::s3_error!(
                        InternalError,
                        "full-object multipart checksums require CRC"
                    ));
                }
            };
            let mut combined = None;
            for (checksum, part_length) in parts {
                if checksum.len() != length {
                    return Err(s3s::s3_error!(
                        InternalError,
                        "invalid stored part checksum length"
                    ));
                }
                let mut bytes = [0_u8; 8];
                bytes[8 - length..].copy_from_slice(checksum);
                let value = u64::from_be_bytes(bytes);
                combined = Some(match combined {
                    None => value,
                    Some(previous) => {
                        crc_fast::checksum_combine(algorithm, previous, value, part_length)
                    }
                });
                count += 1;
            }
            if !(1..=10_000).contains(&count) {
                return Err(s3s::s3_error!(InternalError, "invalid checksum part count"));
            }
            let bytes = combined
                .ok_or_else(|| s3s::s3_error!(InternalError, "missing combined checksum"))?
                .to_be_bytes();
            Ok(STANDARD.encode(&bytes[8 - length..]))
        }
        _ => Err(s3s::s3_error!(
            InternalError,
            "invalid stored checksum type"
        )),
    }
}

/// Check an optional composite count suffix as well as the raw digest.
/// Completion accepts the digest alone or the returned digest-count form.
pub(crate) fn verify_complete_checksum(
    expected: &str,
    actual: &str,
    configuration: &crate::metadata::MultipartChecksum,
    part_count: usize,
) -> S3Result<()> {
    let expected = if configuration.checksum_type.as_str() == ChecksumType::COMPOSITE {
        if let Some((digest, suffix)) = expected.rsplit_once('-') {
            let count = suffix
                .parse::<usize>()
                .ok()
                .filter(|count| (1..=10_000).contains(count))
                .ok_or_else(|| {
                    s3s::s3_error!(InvalidDigest, "invalid composite checksum part count")
                })?;
            if count != part_count {
                return Err(s3s::s3_error!(
                    BadDigest,
                    "composite checksum part count mismatch"
                ));
            }
            digest
        } else {
            expected
        }
    } else {
        expected
    };
    let expected = decode_checksum(expected, &configuration.algorithm)?;
    let digest = if configuration.checksum_type.as_str() == ChecksumType::COMPOSITE {
        actual
            .rsplit_once('-')
            .map(|(digest, _)| digest)
            .ok_or_else(|| s3s::s3_error!(InternalError, "missing computed composite part count"))?
    } else {
        actual
    };
    let actual = decode_checksum(digest, &configuration.algorithm)
        .map_err(|error| s3s::s3_error!(error, InternalError, "invalid computed checksum"))?;
    if expected != actual {
        return Err(s3s::s3_error!(
            BadDigest,
            "checksum does not match multipart object"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(name: &str, bytes: &[u8]) -> S3Result<Vec<u8>> {
        let mut hasher = ChecksumHasher::default();
        enable_checksum(&mut hasher, name)?;
        hasher.update(bytes);
        checksum_bytes(
            &hasher.finalize(),
            &ChecksumAlgorithm::from(name.to_owned()),
        )
    }

    #[test]
    fn combined_crcs_match_the_hash_of_the_complete_object() -> S3Result<()> {
        let data = b"123456789abcdefghi";
        for name in ["CRC32", "CRC32C", "CRC64NVME"] {
            let configuration = crate::metadata::MultipartChecksum {
                algorithm: ChecksumAlgorithm::from_static(name),
                checksum_type: ChecksumType::from_static("FULL_OBJECT"),
            };
            // Include empty parts and unequal lengths, especially the final part.
            for boundaries in [[0, 4], [1, 9], [8, 8], [9, data.len()], [0, 0]] {
                let parts = [
                    &data[..boundaries[0]],
                    &data[boundaries[0]..boundaries[1]],
                    &data[boundaries[1]..],
                ];
                let digests = parts
                    .iter()
                    .map(|part| digest(name, part))
                    .collect::<S3Result<Vec<_>>>()?;
                let combined = complete_checksum(
                    &configuration,
                    digests
                        .iter()
                        .zip(parts)
                        .map(|(digest, part)| (digest.as_slice(), part.len() as u64)),
                )?;
                assert_eq!(
                    combined,
                    STANDARD.encode(digest(name, data)?),
                    "{name} {boundaries:?}"
                );
            }
            let empty = digest(name, b"")?;
            assert_eq!(
                complete_checksum(&configuration, [(empty.as_slice(), 0)])?,
                STANDARD.encode(empty)
            );
        }
        Ok(())
    }

    #[test]
    fn composite_checksums_match_independent_hashlib_vectors() -> S3Result<()> {
        // Python hashlib: H(H(b"abc") + H(b"defghij")), then Base64 and '-2'.
        for (name, expected) in [
            ("MD5", "WJXAFpLgTCO5BMH8dgq9sg==-2"),
            ("SHA1", "G7nxweGZNLfJe1Gtseoo7PGyC+o=-2"),
            ("SHA256", "6AOKemPf7p/GB5zLFHD62bA70EvElPOX8MGC7/59xTU=-2"),
            (
                "SHA512",
                "kL1RidOZv3b+0LmZjti8ZlNvdTvlV/xPsR4Bh9TAoppU2dlUeLvDScA6csxU/tqd67ON1/vghJ/Nj2jW5cMpqA==-2",
            ),
        ] {
            let configuration = crate::metadata::MultipartChecksum {
                algorithm: ChecksumAlgorithm::from_static(name),
                checksum_type: ChecksumType::from_static("COMPOSITE"),
            };
            let first = digest(name, b"abc")?;
            let second = digest(name, b"defghij")?;
            assert_eq!(
                complete_checksum(
                    &configuration,
                    [(first.as_slice(), 3), (second.as_slice(), 7)]
                )?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn completion_checks_digest_and_optional_composite_count() -> S3Result<()> {
        use s3s::S3ErrorCode;
        let mut configuration = crate::metadata::MultipartChecksum {
            algorithm: ChecksumAlgorithm::from_static("CRC32"),
            checksum_type: ChecksumType::from_static("COMPOSITE"),
        };
        let actual = "y/Q5Jg==-2";
        for expected in [actual, "y/Q5Jg=="] {
            verify_complete_checksum(expected, actual, &configuration, 2)?;
        }
        for (expected, code) in [
            ("AAAAAA==-2", S3ErrorCode::BadDigest),
            ("y/Q5Jg==-3", S3ErrorCode::BadDigest),
            ("y/Q5Jg==-0", S3ErrorCode::InvalidDigest),
            ("y/Q5Jg==-x", S3ErrorCode::InvalidDigest),
            ("YQ==-2", S3ErrorCode::InvalidDigest),
            ("not base64-2", S3ErrorCode::InvalidDigest),
        ] {
            assert_eq!(
                verify_complete_checksum(expected, actual, &configuration, 2)
                    .unwrap_err()
                    .code(),
                &code
            );
        }
        configuration.checksum_type = ChecksumType::from_static("FULL_OBJECT");
        verify_complete_checksum("y/Q5Jg==", "y/Q5Jg==", &configuration, 1)?;
        assert_eq!(
            verify_complete_checksum(actual, "y/Q5Jg==", &configuration, 1)
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidDigest
        );
        Ok(())
    }

    #[test]
    fn completion_rejects_invalid_stored_digest_lengths_and_empty_selections() {
        for kind in ["COMPOSITE", "FULL_OBJECT"] {
            let configuration = crate::metadata::MultipartChecksum {
                algorithm: ChecksumAlgorithm::from_static("CRC32"),
                checksum_type: ChecksumType::from_static(kind),
            };
            for parts in [vec![], vec![(&b"abc"[..], 3)]] {
                assert_eq!(
                    complete_checksum(&configuration, parts).unwrap_err().code(),
                    &s3s::S3ErrorCode::InternalError
                );
            }
        }
    }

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
