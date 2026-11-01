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

Final checksum calculation and validation in `CompleteMultipartUpload` remain
to be implemented. The completion handler does not yet consume these records.

Tests cover checksum vectors, signed HTTP streaming trailers, configuration
validation and checksum fields in listings.
