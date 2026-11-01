# S3 adapter

Multipart upload sessions can select a checksum algorithm and a `COMPOSITE`
or `FULL_OBJECT` type in `CreateMultipartUpload`. The resolved configuration
is stored in reserved session metadata.

`UploadPart` reads that configuration before allocating a writer. Composite
uploads require the selected checksum in a header or declared trailer.
Full-object uploads calculate the selected part checksum even when the client
provides no checksum value. Client-provided values are checked, including
`Content-MD5` independently of the selected multipart algorithm. For configured
sessions, individual checksum headers take precedence over the request's
algorithm selector. Effective checksums must include the session's selected
algorithm. Sessions without configuration keep the previous request validation
and do not persist multipart checksums.

After consuming and verifying the body, the handler closes the writer and
stores the selected checksum as raw bytes in the S3 multipart registry. The
record references the returned stream ID. Success is reported only after that
write succeeds. If the session disappears, the request returns `NoSuchUpload`.
A checksum-storage error after closing may leave the new blob part registered.
The handler does not restore or delete that reference, because another upload
may already have replaced it. The client can upload the part again.

`ListParts` reports the configured algorithm and type and retrieves checksums
for the exact streams in the requested page. Values are returned in Base64.
If a checksum is missing, the part remains visible without a checksum field.
This is the adapter's policy for the gap between closing the writer and
persisting its checksum, including interrupted writes. Stored values with an
incorrect length produce an internal error. `ListMultipartUploads` reports
algorithm and type on individual upload entries.

`CompleteMultipartUpload` checks the selected parts' ETags, sizes and stored
checksums before finalizing the blob. Composite uploads require consecutive
part numbers starting at 1 and a matching checksum for each part in the request.
The final checksum hashes the concatenated raw part digests and is returned as
`Base64-N`, where N is the selected part count. Full-object uploads combine
CRC32, CRC32C or CRC64NVME values using each part's length, without reading the
object again. Per-part request checksums are optional for full-object uploads
and are verified when supplied. Full-object and legacy uploads retain support
for increasing, nonconsecutive part numbers.

The final request checksum is optional and, when present, must match the
calculated checksum. For composite requests, the adapter accepts either the
Base64 digest alone or the `Base64-N` form; a supplied count must match. This
input policy has not been checked against live S3. A different checksum type
returns `BadDigest`. A missing stored checksum returns `InvalidPart` before
finalization, including when a writer closed but checksum storage failed.

After finalization, completion checks the selected stream references and each
part's length again before publishing. A concurrent replacement can cause a
rejection that leaves the blob finalized and the session present. Object
publication and session cleanup use separate registries: a cleanup failure can
occur after publication, and a retry can publish another object version.

Completion removes the session's checksum configuration and stores the final
algorithm, type and value in reserved object metadata. It returns the selected
checksum and type in the completion response. `GetObject` and `HeadObject`
strip those internal fields from user metadata; returning dedicated checksum
headers in those operations remains a separate step.

Tests cover checksum vectors and CRC combination, signed HTTP streaming
trailers, configuration validation, completion validation and checksum fields
in listings.
