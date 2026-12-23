//! Minimal HTTP/1.1 transport over `std::net::TcpStream` for loopback requests.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::config::{resolve_addresses, Endpoint};
use crate::error::ClientError;

/// Upper bound for a response (headers and body). Entries are at most 16 MiB
/// of plaintext, which is about 22 MiB after base64 encoding.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// A parsed HTTP response.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    /// Whether the connection can be reused for another request.
    pub(crate) keep_alive: bool,
}

struct ParsedHead {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
    keep_alive: bool,
}

struct ReadFailure {
    error: ClientError,
    /// True when a timeout interrupted the read (never retried).
    timed_out: bool,
    /// True when at least one response byte was already received.
    received_bytes: bool,
}

struct AttemptFailure {
    error: ClientError,
    /// True when a reused idle connection can be retried once on a fresh one.
    retry_on_reused: bool,
}

/// Sends raw request bytes and reads the full response, reusing an idle stream
/// from `idle_stream` when possible and storing it back on success.
///
/// When a reused idle stream fails to send or fails to receive any response
/// bytes before EOF or a connection error (for example the server closed an
/// idle keep-alive socket), the request is retried once on a fresh connection.
pub(crate) fn send_request(
    endpoint: &Endpoint,
    timeout: Duration,
    request: &[u8],
    idle_stream: &mut Option<TcpStream>,
) -> Result<HttpResponse, ClientError> {
    if let Some(mut stream) = idle_stream.take() {
        match attempt_on_stream(&mut stream, endpoint, timeout, request) {
            Ok(response) => {
                if response.keep_alive {
                    *idle_stream = Some(stream);
                }
                return Ok(response);
            }
            Err(failure) => {
                // Never put a failed or partially-read stream back into reuse.
                drop(stream);
                if !failure.retry_on_reused {
                    return Err(failure.error);
                }
            }
        }
    }

    // Fresh connection (first request, or the single retry after stale reuse).
    let mut stream = connect(endpoint, timeout)?;
    match attempt_on_stream(&mut stream, endpoint, timeout, request) {
        Ok(response) => {
            if response.keep_alive {
                *idle_stream = Some(stream);
            }
            Ok(response)
        }
        Err(failure) => Err(failure.error),
    }
}

fn attempt_on_stream(
    stream: &mut TcpStream,
    endpoint: &Endpoint,
    timeout: Duration,
    request: &[u8],
) -> Result<HttpResponse, AttemptFailure> {
    if let Err(error) = stream.write_all(request).and_then(|()| stream.flush()) {
        let timed_out = is_timeout(&error);
        let error = if timed_out {
            ClientError::connection_error(format!(
                "request to {} timed out after {} ms while sending",
                endpoint.base_url,
                timeout.as_millis()
            ))
        } else {
            ClientError::connection_error(format!(
                "failed to send request to {}: {error}",
                endpoint.base_url
            ))
        };
        return Err(AttemptFailure {
            error,
            retry_on_reused: !timed_out,
        });
    }
    read_response(stream, endpoint, timeout).map_err(|failure| AttemptFailure {
        error: failure.error,
        retry_on_reused: !failure.timed_out && !failure.received_bytes,
    })
}

fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<TcpStream, ClientError> {
    let addresses = resolve_addresses(endpoint)?;
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => {
                configure_stream(&stream, timeout)?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    let error = last_error.expect("resolve_addresses returns at least one address");
    if is_timeout(&error) {
        Err(ClientError::connection_error(format!(
            "connection to {} timed out after {} ms",
            endpoint.base_url,
            timeout.as_millis()
        )))
    } else {
        Err(ClientError::connection_error(format!(
            "cannot connect to {}: {error}",
            endpoint.base_url
        )))
    }
}

fn configure_stream(stream: &TcpStream, timeout: Duration) -> Result<(), ClientError> {
    let timeout_error = |error: std::io::Error| {
        ClientError::invalid_input(format!("invalid timeout {timeout:?}: {error}"))
    };
    stream
        .set_read_timeout(Some(timeout))
        .map_err(timeout_error)?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(timeout_error)?;
    let _ = stream.set_nodelay(true);
    Ok(())
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

fn read_chunk(stream: &mut TcpStream, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match stream.read(buffer) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn read_response(
    stream: &mut TcpStream,
    endpoint: &Endpoint,
    timeout: Duration,
) -> Result<HttpResponse, ReadFailure> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut search_from = 0usize;
    let mut head: Option<(usize, ParsedHead)> = None;
    let mut expected_total: Option<usize> = None;

    loop {
        // Find the final non-1xx header block, skipping interim 1xx blocks.
        while head.is_none() {
            let Some(relative) = find_bytes(&buffer[search_from..], b"\r\n\r\n") else {
                break;
            };
            let position = search_from + relative;
            let mut parsed = parse_head(&buffer[search_from..position], &endpoint.base_url)
                .map_err(|error| ReadFailure {
                    error,
                    timed_out: false,
                    received_bytes: true,
                })?;
            if (100..200).contains(&parsed.status) {
                if parsed.status == 101 {
                    return Err(ReadFailure {
                        error: ClientError::invalid_response(format!(
                            "HTTP 101 Switching Protocols from {} is not supported",
                            endpoint.base_url
                        )),
                        timed_out: false,
                        received_bytes: true,
                    });
                }
                search_from = position + 4;
                continue;
            }
            if parsed.status == 204 || parsed.status == 304 {
                // Responses that never carry a body are complete after headers.
                expected_total = Some(position + 4);
            } else if let Some(length) = parsed.content_length {
                let total = position + 4 + length;
                if total > MAX_RESPONSE_BYTES {
                    return Err(ReadFailure {
                        error: response_too_large(endpoint),
                        timed_out: false,
                        received_bytes: true,
                    });
                }
                expected_total = Some(total);
            } else if !parsed.chunked {
                // Close-delimited body: connection cannot be reused afterwards.
                parsed.keep_alive = false;
            }
            head = Some((position, parsed));
            break;
        }

        if let Some((position, parsed)) = &head {
            if parsed.chunked {
                match try_decode_chunked(&buffer[position + 4..]) {
                    Ok(Some(_)) => break,
                    Ok(None) => {}
                    Err(message) => {
                        return Err(ReadFailure {
                            error: ClientError::invalid_response(format!(
                                "invalid chunked response from {}: {message}",
                                endpoint.base_url
                            )),
                            timed_out: false,
                            received_bytes: true,
                        });
                    }
                }
            } else if let Some(total) = expected_total {
                if buffer.len() >= total {
                    break;
                }
            }
        }

        let read = match read_chunk(stream, &mut chunk) {
            Ok(read) => read,
            Err(error) if is_timeout(&error) => {
                return Err(ReadFailure {
                    error: ClientError::connection_error(format!(
                        "request to {} timed out after {} ms waiting for response",
                        endpoint.base_url,
                        timeout.as_millis()
                    )),
                    timed_out: true,
                    received_bytes: !buffer.is_empty(),
                });
            }
            Err(error) => {
                return Err(ReadFailure {
                    error: ClientError::connection_error(format!(
                        "failed to read response from {}: {error}",
                        endpoint.base_url
                    )),
                    timed_out: false,
                    received_bytes: !buffer.is_empty(),
                });
            }
        };
        if read == 0 {
            if buffer.is_empty() {
                return Err(ReadFailure {
                    error: ClientError::connection_error(format!(
                        "server at {} closed the connection without sending a response",
                        endpoint.base_url
                    )),
                    timed_out: false,
                    received_bytes: false,
                });
            }
            if head.is_none() {
                return Err(ReadFailure {
                    error: ClientError::invalid_response(format!(
                        "incomplete HTTP response headers from {}",
                        endpoint.base_url
                    )),
                    timed_out: false,
                    received_bytes: true,
                });
            }
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > MAX_RESPONSE_BYTES {
            return Err(ReadFailure {
                error: response_too_large(endpoint),
                timed_out: false,
                received_bytes: true,
            });
        }
    }

    let (position, parsed) = head.ok_or_else(|| ReadFailure {
        error: ClientError::invalid_response(format!(
            "incomplete HTTP response headers from {}",
            endpoint.base_url
        )),
        timed_out: false,
        received_bytes: !buffer.is_empty(),
    })?;
    let raw_body = &buffer[position + 4..];
    let mut keep_alive = parsed.keep_alive;
    let body = if parsed.status == 204 || parsed.status == 304 {
        Vec::new()
    } else if parsed.chunked {
        match try_decode_chunked(raw_body) {
            Ok(Some(decoded)) => decoded,
            Ok(None) => {
                return Err(ReadFailure {
                    error: ClientError::invalid_response(format!(
                        "truncated chunked response from {}",
                        endpoint.base_url
                    )),
                    timed_out: false,
                    received_bytes: true,
                });
            }
            Err(message) => {
                return Err(ReadFailure {
                    error: ClientError::invalid_response(format!(
                        "invalid chunked response from {}: {message}",
                        endpoint.base_url
                    )),
                    timed_out: false,
                    received_bytes: true,
                });
            }
        }
    } else if let Some(length) = parsed.content_length {
        if raw_body.len() < length {
            return Err(ReadFailure {
                error: ClientError::invalid_response(format!(
                    "truncated response from {}: expected {length} body bytes, received {}",
                    endpoint.base_url,
                    raw_body.len()
                )),
                timed_out: false,
                received_bytes: true,
            });
        }
        if raw_body.len() != length {
            // Unexpected trailing bytes after a framed body: do not reuse.
            keep_alive = false;
        }
        raw_body[..length].to_vec()
    } else {
        keep_alive = false;
        raw_body.to_vec()
    };

    Ok(HttpResponse {
        status: parsed.status,
        body,
        keep_alive,
    })
}

fn response_too_large(endpoint: &Endpoint) -> ClientError {
    ClientError::invalid_response(format!(
        "response from {} exceeds {MAX_RESPONSE_BYTES} bytes",
        endpoint.base_url
    ))
}

fn parse_head(head_bytes: &[u8], base_url: &str) -> Result<ParsedHead, ClientError> {
    let text = std::str::from_utf8(head_bytes).map_err(|_| {
        ClientError::invalid_response(format!(
            "response headers from {base_url} are not valid UTF-8"
        ))
    })?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(ClientError::invalid_response(format!(
            "malformed HTTP status line from {base_url}"
        )));
    }
    let http_11 = version.eq_ignore_ascii_case("HTTP/1.1");
    let status_text = parts.next().ok_or_else(|| {
        ClientError::invalid_response(format!("missing HTTP status code from {base_url}"))
    })?;
    if status_text.len() != 3 || !status_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ClientError::invalid_response(format!(
            "malformed HTTP status code from {base_url}"
        )));
    }
    let status: u16 = status_text.parse().map_err(|_| {
        ClientError::invalid_response(format!("malformed HTTP status code from {base_url}"))
    })?;

    let mut content_length: Option<usize> = None;
    let mut transfer_encodings: Vec<String> = Vec::new();
    let mut connection_close = false;
    let mut connection_keep_alive = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            ClientError::invalid_response(format!("malformed HTTP header from {base_url}"))
        })?;
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = value.parse().map_err(|_| {
                ClientError::invalid_response(format!("invalid Content-Length from {base_url}"))
            })?;
            if let Some(previous) = content_length {
                if previous != parsed {
                    return Err(ClientError::invalid_response(format!(
                        "conflicting Content-Length headers from {base_url}"
                    )));
                }
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            for token in value.split(',') {
                let token = token.trim().to_ascii_lowercase();
                if !token.is_empty() {
                    transfer_encodings.push(token);
                }
            }
        } else if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    connection_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    connection_keep_alive = true;
                }
            }
        }
    }

    let mut chunked = false;
    for encoding in &transfer_encodings {
        if encoding == "chunked" {
            chunked = true;
        } else if encoding != "identity" {
            return Err(ClientError::invalid_response(format!(
                "unsupported Transfer-Encoding {encoding:?} from {base_url}"
            )));
        }
    }
    if chunked {
        content_length = None;
    }
    let keep_alive = !connection_close && (http_11 || connection_keep_alive);
    Ok(ParsedHead {
        status,
        content_length,
        chunked,
        keep_alive,
    })
}

/// Decodes a chunked body. Returns `Ok(None)` when more bytes are needed.
fn try_decode_chunked(raw: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut output = Vec::new();
    let mut position = 0usize;
    loop {
        let Some(offset) = find_bytes(&raw[position..], b"\r\n") else {
            return Ok(None);
        };
        let line_end = position + offset;
        let line = std::str::from_utf8(&raw[position..line_end])
            .map_err(|_| "chunk size is not valid ASCII".to_string())?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() {
            return Err("empty chunk size".to_string());
        }
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("invalid chunk size {size_text:?}"))?;
        position = line_end + 2;
        if size == 0 {
            // Consume optional trailers until the terminating empty line.
            loop {
                let Some(offset) = find_bytes(&raw[position..], b"\r\n") else {
                    return Ok(None);
                };
                let trailer_end = position + offset;
                if trailer_end == position {
                    return Ok(Some(output));
                }
                position = trailer_end + 2;
            }
        }
        let Some(end) = position
            .checked_add(size)
            .and_then(|value| value.checked_add(2))
        else {
            return Err("chunk size overflow".to_string());
        };
        if raw.len() < end {
            return Ok(None);
        }
        output.extend_from_slice(&raw[position..position + size]);
        if &raw[position + size..end] != b"\r\n" {
            return Err("chunk data is not followed by CRLF".to_string());
        }
        position = end;
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_header_terminator_and_byte_sequences() {
        assert_eq!(find_bytes(b"abc\r\n\r\ndef", b"\r\n\r\n"), Some(3));
        assert_eq!(find_bytes(b"abc", b"\r\n\r\n"), None);
        assert_eq!(find_bytes(b"", b"x"), None);
    }

    #[test]
    fn chunked_decoder_handles_partial_extensions_and_trailers() {
        assert_eq!(
            try_decode_chunked(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").unwrap(),
            Some(b"hello world".to_vec())
        );
        assert_eq!(try_decode_chunked(b"0\r\n\r\n").unwrap(), Some(Vec::new()));
        assert_eq!(try_decode_chunked(b"5\r\nhello\r\n").unwrap(), None);
        assert_eq!(
            try_decode_chunked(b"5;ext=1\r\nhello\r\n0\r\nX-Trailer: 1\r\n\r\n").unwrap(),
            Some(b"hello".to_vec())
        );
        assert!(try_decode_chunked(b"zz\r\nhello\r\n0\r\n\r\n").is_err());
        assert!(try_decode_chunked(b"5\r\nhelloXX").is_err());
    }

    #[test]
    fn parses_status_headers_case_insensitively() {
        let head = parse_head(
            b"HTTP/1.1 507 Insufficient Storage\r\ncontent-length: 12\r\nX-Test: yes",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert_eq!(head.status, 507);
        assert_eq!(head.content_length, Some(12));
        assert!(!head.chunked);
        assert!(head.keep_alive);

        let head = parse_head(
            b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 99",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert!(head.chunked);
        assert_eq!(head.content_length, None);
        assert!(!head.keep_alive);

        let head = parse_head(
            b"HTTP/1.0 200 OK\r\nConnection: Keep-Alive\r\nContent-Length: 2",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert!(head.keep_alive);

        let head = parse_head(
            b"HTTP/1.1 200 OK\r\nConnection: keep-alive, close\r\nContent-Length: 2",
            "http://127.0.0.1:1",
        )
        .unwrap();
        assert!(!head.keep_alive);

        assert!(parse_head(b"NOT HTTP", "http://127.0.0.1:1").is_err());
        assert!(parse_head(b"HTTP/1.1 20 OK", "http://127.0.0.1:1").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nbad header", "http://127.0.0.1:1").is_err());
        assert!(parse_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2",
            "http://127.0.0.1:1"
        )
        .is_err());
        assert!(parse_head(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip",
            "http://127.0.0.1:1"
        )
        .is_err());
    }
}
