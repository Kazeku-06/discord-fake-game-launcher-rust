//! Discord Rich Presence IPC protocol helpers.
//!
//! Mirrors `electron/src/discord-rpc.js`: frames are an 8-byte little-endian
//! header (opcode `u32` + payload length `u32`) followed by the JSON payload.
//! This module holds the pure protocol pieces — constants, frame encode/decode,
//! pipe path resolution, the platform connection type, and the shared message
//! types used by `publish_discord_activity` (task 5.3).

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, Result};

// ── Protocol constants ────────────────────────────────────────────────────────
pub const HANDSHAKE: u32 = 0;
pub const FRAME: u32 = 1;
pub const CLOSE: u32 = 2;
pub const PING: u32 = 3;
pub const PONG: u32 = 4;

pub const HEADER_SIZE: usize = 8;
pub const MAX_PAYLOAD_SIZE: usize = 1024 * 1024; // 1 MB
pub const RESPONSE_TIMEOUT_MS: u64 = 10_000;

// ── Frame encode / decode ─────────────────────────────────────────────────────

/// Encode a frame: 8-byte header (opcode LE u32 + length LE u32) followed by payload.
pub fn encode_frame(opcode: u32, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_SIZE + payload.len());
    buf.extend_from_slice(&opcode.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Encode a JSON-serialisable value as a FRAME or HANDSHAKE payload.
pub fn encode_json_frame<T: Serialize>(
    opcode: u32,
    value: &T,
) -> Result<Vec<u8>, serde_json::Error> {
    let json = serde_json::to_vec(value)?;
    Ok(encode_frame(opcode, &json))
}

/// Parse the header from the front of `buf`.
/// Returns `Some((opcode, payload_length))` when at least HEADER_SIZE bytes are available.
///
/// `MAX_PAYLOAD_SIZE` enforcement on the decoded length is the caller's
/// responsibility (see `publish_discord_activity`, task 5.3).
pub fn decode_header(buf: &[u8]) -> Option<(u32, usize)> {
    if buf.len() < HEADER_SIZE {
        return None;
    }
    let opcode = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let length = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
    Some((opcode, length))
}

// ── Pipe / socket path ────────────────────────────────────────────────────────

/// Return the platform-specific IPC path for `index` (0–9).
/// Windows : `\\.\pipe\discord-ipc-{index}`
/// Linux   : `{XDG_RUNTIME_DIR|TMPDIR|/tmp}/discord-ipc-{index}`
pub fn discord_pipe_path(index: u8) -> String {
    #[cfg(target_os = "windows")]
    {
        format!(r"\\.\pipe\discord-ipc-{}", index)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let base = std::env::var("XDG_RUNTIME_DIR")
            .or_else(|_| std::env::var("TMPDIR"))
            .unwrap_or_else(|_| "/tmp".to_string());
        format!("{}/discord-ipc-{}", base, index)
    }
}

// ── Connection type ───────────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
pub type DiscordStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(not(target_os = "windows"))]
pub type DiscordStream = tokio::net::UnixStream;

// ── Connection ────────────────────────────────────────────────────────────────

/// Try to connect to the Discord IPC on pipe indices 0–9 (Requirement 6.2).
///
/// Each attempt has a 300 ms connect timeout, mirroring the Electron
/// `connectToDiscord` timeout in `electron/src/discord-rpc.js`. The first
/// successful connection is returned; if every pipe fails, the descriptive
/// "IPC unavailable" error is returned (Requirement 6.5). The cancellation
/// token is checked before every attempt and raced against each connect so a
/// stopped game aborts promptly instead of waiting out the pipe sweep.
pub async fn connect_to_discord(cancel: &CancellationToken) -> Result<DiscordStream> {
    const CONNECT_TIMEOUT_MS: u64 = 300;

    for index in 0u8..10 {
        if cancel.is_cancelled() {
            return Err(AppError::App(
                "Discord IPC connection cancelled.".to_string(),
            ));
        }

        let path = discord_pipe_path(index);

        let attempt = tokio::time::timeout(
            std::time::Duration::from_millis(CONNECT_TIMEOUT_MS),
            connect_one(&path),
        );

        let connect_result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(AppError::App(
                    "Discord IPC connection cancelled.".to_string(),
                ));
            }
            result = attempt => result,
        };

        match connect_result {
            // Connected — hand the stream back for the handshake (task 5.3).
            Ok(Ok(stream)) => return Ok(stream),
            // Timeout or connection error on this pipe: try the next index.
            _ => continue,
        }
    }

    Err(AppError::App(
        "Discord desktop IPC is unavailable.".to_string(),
    ))
}

/// Open a single pipe/socket endpoint, boxed behind the async runtime so both
/// platform implementations can share the same timeout wrapper above.
#[cfg(target_os = "windows")]
async fn connect_one(path: &str) -> std::io::Result<DiscordStream> {
    // `ClientOptions::open` is a synchronous OS handle open (fast), so run it on
    // the blocking pool to keep the surrounding timeout a real async deadline.
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        tokio::net::windows::named_pipe::ClientOptions::new().open(path)
    })
    .await
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?
}

#[cfg(not(target_os = "windows"))]
async fn connect_one(path: &str) -> std::io::Result<DiscordStream> {
    tokio::net::UnixStream::connect(path).await
}


// ── Shared message types used by publish_discord_activity (task 5.3) ─────────

#[derive(Serialize)]
pub struct HandshakePayload<'a> {
    pub v: u32,
    pub client_id: &'a str,
}

#[derive(Deserialize)]
pub struct RpcMessage {
    pub cmd: Option<String>,
    pub evt: Option<String>,
    pub nonce: Option<String>,
    pub data: Option<serde_json::Value>,
    // CLOSE frames put the reason at the top level rather than under `data`.
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Serialize)]
pub struct SetActivityArgs<'a> {
    pub pid: u32,
    pub activity: ActivityPayload<'a>,
}

#[derive(Serialize)]
pub struct ActivityPayload<'a> {
    pub name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets: Option<ActivityAssets<'a>>,
    pub timestamps: ActivityTimestamps,
}

#[derive(Serialize)]
pub struct ActivityAssets<'a> {
    pub large_image: &'a str,
}

#[derive(Serialize)]
pub struct ActivityTimestamps {
    pub start: u64,
}

#[derive(Serialize)]
pub struct SetActivityCommand<'a> {
    pub cmd: &'a str,
    pub args: SetActivityArgs<'a>,
    pub nonce: &'a str,
}

// ── Activity publication (task 5.3) ──────────────────────────────────────────

/// Owned inputs for one Rich Presence publication (constructed by the launch
/// flow in task 5.4).
pub struct ActivityArgs {
    pub client_id: String,
    pub pid: u32,
    pub name: String,
    pub artwork_url: Option<String>,
}

/// Truncate a game name to 128 characters (Requirement 6.3), mirroring the
/// Electron `[...name].slice(0, 128)` — counted in characters, not bytes.
pub fn truncate_activity_name(name: &str) -> String {
    name.chars().take(128).collect()
}

/// Pop the next complete frame off `buf`, validating the declared payload
/// length against `MAX_PAYLOAD_SIZE`.
///
/// * `Ok(None)` — not enough buffered bytes yet (header or payload incomplete).
/// * `Ok(Some((opcode, payload)))` — a whole frame, removed from `buf`.
/// * `Err` — declared length exceeds `MAX_PAYLOAD_SIZE` (protocol violation).
fn take_frame(buf: &mut Vec<u8>) -> Result<Option<(u32, Vec<u8>)>> {
    let Some((opcode, length)) = decode_header(buf) else {
        return Ok(None);
    };
    if length > MAX_PAYLOAD_SIZE {
        return Err(AppError::App(
            "Invalid Discord RPC frame length.".to_string(),
        ));
    }
    if buf.len() < HEADER_SIZE + length {
        return Ok(None);
    }
    let payload = buf[HEADER_SIZE..HEADER_SIZE + length].to_vec();
    buf.drain(..HEADER_SIZE + length);
    Ok(Some((opcode, payload)))
}

use tokio::io::AsyncWriteExt;

async fn write_bytes<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: &[u8],
) -> Result<()> {
    stream
        .write_all(bytes)
        .await
        .map_err(|e| AppError::Io(e.to_string()))
}

/// Connect to the Discord IPC and publish a Rich Presence activity
/// (Requirements 6.2–6.8).
///
/// Flow: HANDSHAKE → wait for the READY DISPATCH → send SET_ACTIVITY with
/// `pid`, the game name truncated to 128 characters, `timestamps.start`, and
/// `assets.large_image` when artwork exists → resolve on the SET_ACTIVITY ack
/// matching our nonce. PING frames are answered with PONG carrying the same
/// payload (Requirement 6.8). Every read wait carries a 10-second timeout
/// whose stage label reflects whether READY has arrived (Requirement 6.7).
/// CLOSE and ERROR frames surface Discord's own message (Requirement 6.4);
/// a cancelled token aborts promptly (Requirement 6.6).
pub async fn publish_discord_activity(
    args: ActivityArgs,
    cancel: &CancellationToken,
) -> Result<()> {
    let stream = connect_to_discord(cancel).await?;
    publish_over(stream, args, cancel).await
}

/// The protocol loop of `publish_discord_activity`, isolated over any
/// read/write stream so tests can drive it against an in-memory duplex.
async fn publish_over<S>(
    mut stream: S,
    args: ActivityArgs,
    cancel: &CancellationToken,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncReadExt;

    let handshake = encode_json_frame(
        HANDSHAKE,
        &HandshakePayload {
            v: 1,
            client_id: &args.client_id,
        },
    )?;
    write_bytes(&mut stream, &handshake).await?;

    let nonce = uuid::Uuid::new_v4().to_string();
    let mut buf: Vec<u8> = Vec::new();
    let mut scratch = [0u8; 4096];
    let mut ready = false;

    loop {
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(AppError::App(
                    "Discord RPC activity cancelled.".to_string(),
                ));
            }
            outcome = tokio::time::timeout(
                std::time::Duration::from_millis(RESPONSE_TIMEOUT_MS),
                stream.read(&mut scratch),
            ) => outcome,
        };

        match read {
            // Requirement 6.7: 10 s per wait, labelled by protocol stage.
            Err(_) => {
                let stage = if ready {
                    "activity acknowledgement"
                } else {
                    "handshake"
                };
                return Err(AppError::App(format!(
                    "Discord RPC timed out waiting for the {stage}."
                )));
            }
            Ok(Err(e)) => return Err(AppError::Io(e.to_string())),
            // Peer went away mid-conversation.
            Ok(Ok(0)) => {
                return Err(AppError::App(
                    "Discord RPC connection closed.".to_string(),
                ));
            }
            Ok(Ok(n)) => buf.extend_from_slice(&scratch[..n]),
        }

        // Consume every complete frame currently buffered.
        while let Some((opcode, payload)) = take_frame(&mut buf)? {
            // Requirement 6.8: echo PING payloads back as PONG.
            if opcode == PING {
                write_bytes(&mut stream, &encode_frame(PONG, &payload)).await?;
                continue;
            }
            if opcode != FRAME && opcode != CLOSE {
                continue;
            }

            let msg: RpcMessage = serde_json::from_slice(&payload)
                .map_err(|e| AppError::Json(e.to_string()))?;

            // Requirement 6.4: CLOSE and ERROR frames carry Discord's reason.
            if opcode == CLOSE || msg.evt.as_deref() == Some("ERROR") {
                let detail = msg
                    .data
                    .as_ref()
                    .and_then(|d| d.get("message"))
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| msg.message.clone())
                    .unwrap_or_else(|| "Discord rejected Rich Presence.".to_string());
                return Err(AppError::App(detail));
            }

            // Requirement 6.3: READY DISPATCH triggers the SET_ACTIVITY send.
            if !ready
                && msg.cmd.as_deref() == Some("DISPATCH")
                && msg.evt.as_deref() == Some("READY")
            {
                ready = true;

                let name = truncate_activity_name(&args.name);
                let start = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let activity = ActivityPayload {
                    name: &name,
                    assets: args
                        .artwork_url
                        .as_deref()
                        .map(|url| ActivityAssets { large_image: url }),
                    timestamps: ActivityTimestamps { start },
                };
                let command = SetActivityCommand {
                    cmd: "SET_ACTIVITY",
                    args: SetActivityArgs {
                        pid: args.pid,
                        activity,
                    },
                    nonce: &nonce,
                };
                let frame = encode_json_frame(FRAME, &command)?;
                write_bytes(&mut stream, &frame).await?;
                continue;
            }

            // Requirement 6.3: ack identified by our own nonce.
            if ready
                && msg.cmd.as_deref() == Some("SET_ACTIVITY")
                && msg.nonce.as_deref() == Some(&nonce)
            {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_frame_writes_le_header_then_payload() {
        let payload = br#"{"v":1}"#;
        let frame = encode_frame(HANDSHAKE, payload);
        assert_eq!(frame.len(), HEADER_SIZE + payload.len());
        assert_eq!(&frame[0..4], &HANDSHAKE.to_le_bytes());
        assert_eq!(&frame[4..8], &(payload.len() as u32).to_le_bytes());
        assert_eq!(&frame[8..], payload);
    }

    #[test]
    fn encode_frame_uses_little_endian_not_big_endian() {
        // opcode 0x01020304 must appear as bytes 04 03 02 01.
        let frame = encode_frame(0x0102_0304, &[]);
        assert_eq!(frame, vec![0x04, 0x03, 0x02, 0x01, 0, 0, 0, 0]);
    }

    #[test]
    fn decode_header_round_trips_encode_frame() {
        for opcode in [HANDSHAKE, FRAME, CLOSE, PING, PONG] {
            let payload = b"hello discord";
            let frame = encode_frame(opcode, payload);
            assert_eq!(decode_header(&frame), Some((opcode, payload.len())));
            // Payload bytes sit exactly after HEADER_SIZE.
            assert_eq!(&frame[HEADER_SIZE..HEADER_SIZE + payload.len()], payload);
        }
    }

    #[test]
    fn decode_header_rejects_short_buffers() {
        assert_eq!(decode_header(&[]), None);
        assert_eq!(decode_header(&[0; 7]), None);
        assert_eq!(decode_header(&[0; HEADER_SIZE]), Some((0, 0)));
    }

    #[test]
    fn encode_json_frame_embeds_serialised_payload() {
        let handshake = HandshakePayload {
            v: 1,
            client_id: "123456789012345678",
        };
        let frame = encode_json_frame(HANDSHAKE, &handshake).expect("serialisation");
        let (opcode, length) = decode_header(&frame).expect("header");
        assert_eq!(opcode, HANDSHAKE);
        assert_eq!(frame.len(), HEADER_SIZE + length);
        let json: serde_json::Value =
            serde_json::from_slice(&frame[HEADER_SIZE..]).expect("payload JSON");
        assert_eq!(json["v"], 1);
        assert_eq!(json["client_id"], "123456789012345678");
    }

    #[test]
    fn encode_json_frame_set_activity_shape_matches_protocol() {
        let command = SetActivityCommand {
            cmd: "SET_ACTIVITY",
            args: SetActivityArgs {
                pid: 4242,
                activity: ActivityPayload {
                    name: "Halo 2",
                    assets: Some(ActivityAssets {
                        large_image: "https://example.invalid/a.png",
                    }),
                    timestamps: ActivityTimestamps { start: 1_700_000_000 },
                },
            },
            nonce: "nonce-1",
        };
        let frame = encode_json_frame(FRAME, &command).expect("serialisation");
        let (opcode, _) = decode_header(&frame).expect("header");
        assert_eq!(opcode, FRAME);
        let json: serde_json::Value =
            serde_json::from_slice(&frame[HEADER_SIZE..]).expect("payload JSON");
        assert_eq!(json["cmd"], "SET_ACTIVITY");
        assert_eq!(json["nonce"], "nonce-1");
        assert_eq!(json["args"]["pid"], 4242);
        assert_eq!(json["args"]["activity"]["name"], "Halo 2");
        assert_eq!(
            json["args"]["activity"]["assets"]["large_image"],
            "https://example.invalid/a.png"
        );
        assert_eq!(json["args"]["activity"]["timestamps"]["start"], 1_700_000_000);
    }

    #[test]
    fn set_activity_without_assets_omits_assets_field() {
        let command = SetActivityCommand {
            cmd: "SET_ACTIVITY",
            args: SetActivityArgs {
                pid: 1,
                activity: ActivityPayload {
                    name: "Game",
                    assets: None,
                    timestamps: ActivityTimestamps { start: 99 },
                },
            },
            nonce: "n",
        };
        let frame = encode_json_frame(FRAME, &command).expect("serialisation");
        let json: serde_json::Value =
            serde_json::from_slice(&frame[HEADER_SIZE..]).expect("payload JSON");
        let activity = &json["args"]["activity"];
        assert!(activity.get("assets").is_none());
        assert_eq!(activity["name"], "Game");
        assert_eq!(activity["timestamps"]["start"], 99);
    }

    #[test]
    fn rpc_message_parses_ready_dispatch_and_error_evt() {
        let ready = br#"{"cmd":"DISPATCH","evt":"READY","data":{"v":1}}"#;
        let msg: RpcMessage = serde_json::from_slice(ready).expect("READY");
        assert_eq!(msg.cmd.as_deref(), Some("DISPATCH"));
        assert_eq!(msg.evt.as_deref(), Some("READY"));
        assert!(msg.nonce.is_none());

        let error = br#"{"cmd":"SET_ACTIVITY","evt":"ERROR","nonce":"n","data":{"message":"nope"}}"#;
        let msg: RpcMessage = serde_json::from_slice(error).expect("ERROR");
        assert_eq!(msg.nonce.as_deref(), Some("n"));
        assert_eq!(msg.data.as_ref().unwrap()["message"], "nope");
    }

    #[test]
    fn ping_and_pong_share_the_same_encoder() {
        // Requirement 6.8: a PONG reply reuses the frame encoder with the PING payload.
        let ping_payload = b"keepalive";
        let ping = encode_frame(PING, ping_payload);
        let pong = encode_frame(PONG, &ping[HEADER_SIZE..]);
        assert_eq!(&ping[HEADER_SIZE..], &pong[HEADER_SIZE..]);
        assert_eq!(decode_header(&pong), Some((PONG, ping_payload.len())));
    }

    #[test]
    fn pipe_path_names_the_requested_index() {
        for index in 0..=9u8 {
            let path = discord_pipe_path(index);
            assert!(
                path.contains(&format!("discord-ipc-{}", index)),
                "path {:?} missing index {}",
                path,
                index
            );
        }
    }

    #[tokio::test]
    async fn connect_to_discord_reports_cancellation_immediately() {
        // Requirement 6.6 (connection phase): a pre-cancelled token surfaces the
        // cancellation error, not the "all pipes exhausted" message.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = connect_to_discord(&cancel)
            .await
            .expect_err("cancelled token must error");
        assert!(
            err.to_string().contains("cancelled"),
            "unexpected error: {err}"
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn connect_to_discord_returns_stream_when_a_pipe_answers() {
        // Bind a local server on the last pipe index (Discord itself listens on
        // ipc-0), so the sweep's indices 0–8 fail and index 9 connects.
        let server_path = discord_pipe_path(9);
        let _server = tokio::net::windows::named_pipe::ServerOptions::new()
            .create(&server_path)
            .expect("create test pipe server");

        let cancel = CancellationToken::new();
        let stream = connect_to_discord(&cancel)
            .await
            .expect("a listening pipe must be connected");
        // The client is a real named-pipe handle connected to the server above.
        drop(stream);
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn connect_to_discord_returns_stream_when_a_socket_answers() {
        use tokio::net::UnixListener;

        let socket_path = discord_pipe_path(9);
        // Discord only ever binds discord-ipc-0, so index 9 is ours to use;
        // clear any stale socket file left by a previous test run.
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).expect("bind test unix socket");

        let cancel = CancellationToken::new();
        let stream = connect_to_discord(&cancel)
            .await
            .expect("a listening socket must be connected");
        drop(stream);
        drop(listener);
        let _ = std::fs::remove_file(&socket_path);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn pipe_path_uses_windows_named_pipe_prefix() {
        assert_eq!(discord_pipe_path(3), r"\\.\pipe\discord-ipc-3");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn pipe_path_uses_unix_socket_directory() {
        let path = discord_pipe_path(0);
        assert!(path.starts_with('/') || path.contains("discord-ipc-0"));
        assert!(path.ends_with("/discord-ipc-0") || path.ends_with("discord-ipc-0"));
    }

    // ── Task 5.3: publication loop ─────────────────────────────────────────

    /// Read exactly one framed message from a test peer.
    async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut R,
    ) -> std::io::Result<(u32, Vec<u8>)> {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; HEADER_SIZE];
        reader.read_exact(&mut header).await?;
        let opcode = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let length =
            u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; length];
        reader.read_exact(&mut payload).await?;
        Ok((opcode, payload))
    }

    fn sample_args(name: &str) -> ActivityArgs {
        ActivityArgs {
            client_id: "123456789012345678".to_string(),
            pid: 4242,
            name: name.to_string(),
            artwork_url: Some("https://example.invalid/art.png".to_string()),
        }
    }

    #[test]
    fn activity_name_truncates_to_128_characters_not_bytes() {
        // Requirement 6.3: over-length names are cut at 128 chars.
        let long = truncate_activity_name(&"A".repeat(300));
        assert_eq!(long.chars().count(), 128);
        assert_eq!(long, "A".repeat(128));

        // Multibyte characters count as one character each.
        let accents = truncate_activity_name(&"é".repeat(200));
        assert_eq!(accents.chars().count(), 128);
        assert!(accents.len() > 128);

        // At or below the limit the name passes through unchanged.
        assert_eq!(truncate_activity_name("Halo 2"), "Halo 2");
        assert_eq!(truncate_activity_name(&"B".repeat(128)), "B".repeat(128));
    }

    #[test]
    fn take_frame_waits_for_complete_frames_and_drains_in_order() {
        let first = encode_frame(FRAME, br#"{"cmd":"DISPATCH"}"#);
        let second = encode_frame(PING, b"keepalive");

        // Only part of the first frame buffered → nothing consumable yet.
        let mut buf: Vec<u8> = first[..first.len() - 3].to_vec();
        assert!(matches!(take_frame(&mut buf), Ok(None)));
        assert_eq!(buf.len(), first.len() - 3);

        // Complete the first frame and append the second.
        buf.extend_from_slice(&first[first.len() - 3..]);
        buf.extend_from_slice(&second);
        let (opcode, payload) = take_frame(&mut buf).expect("first frame");
        assert_eq!(opcode, FRAME);
        assert_eq!(payload, br#"{"cmd":"DISPATCH"}"#.to_vec());

        let (opcode, payload) = take_frame(&mut buf).expect("second frame");
        assert_eq!(opcode, PING);
        assert_eq!(payload, b"keepalive".to_vec());

        // Both frames fully drained.
        assert!(matches!(take_frame(&mut buf), Ok(None)));
        assert!(buf.is_empty());
    }

    #[test]
    fn take_frame_rejects_oversized_declared_length() {
        let mut header = Vec::new();
        header.extend_from_slice(&FRAME.to_le_bytes());
        header.extend_from_slice(&((MAX_PAYLOAD_SIZE as u32) + 1).to_le_bytes());
        let err = take_frame(&mut header).expect_err("oversized length must error");
        assert!(err.to_string().contains("Invalid Discord RPC frame length"));
    }

    #[tokio::test]
    async fn publish_sends_handshake_then_set_activity_and_resolves_on_ack() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args(&"A".repeat(200));
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        // HANDSHAKE payload carries v=1 and the client id.
        let (opcode, payload) = read_frame(&mut server).await.expect("handshake");
        assert_eq!(opcode, HANDSHAKE);
        let handshake: serde_json::Value =
            serde_json::from_slice(&payload).expect("handshake JSON");
        assert_eq!(handshake["v"], 1);
        assert_eq!(handshake["client_id"], "123456789012345678");

        // READY DISPATCH unblocks the SET_ACTIVITY send (Requirement 6.3).
        let ready = serde_json::json!({"cmd":"DISPATCH","evt":"READY","data":{"v":1}});
        server
            .write_all(&encode_json_frame(FRAME, &ready).expect("serialisation"))
            .await
            .expect("send READY");

        // A PING interleaved before the ack must earn a PONG (Requirement 6.8).
        server
            .write_all(&encode_frame(PING, b"keepalive"))
            .await
            .expect("send PING");

        let (pong_op, pong_payload) =
            read_frame(&mut server).await.expect("pong reply");
        assert_eq!(pong_op, PONG);
        assert_eq!(pong_payload, b"keepalive".to_vec());

        // SET_ACTIVITY carries pid, truncated name, assets, timestamps, nonce.
        let (opcode, payload) =
            read_frame(&mut server).await.expect("set activity frame");
        assert_eq!(opcode, FRAME);
        let set: serde_json::Value =
            serde_json::from_slice(&payload).expect("command JSON");
        assert_eq!(set["cmd"], "SET_ACTIVITY");
        assert_eq!(set["args"]["pid"], 4242);
        assert_eq!(set["args"]["activity"]["name"], "A".repeat(128));
        assert_eq!(
            set["args"]["activity"]["assets"]["large_image"],
            "https://example.invalid/art.png"
        );
        assert!(set["args"]["activity"]["timestamps"]["start"].as_u64().is_some());
        let nonce = set["nonce"].as_str().expect("nonce present").to_string();

        // Ack echoing our nonce resolves the publication.
        let ack = serde_json::json!({"cmd":"SET_ACTIVITY","nonce":nonce});
        server
            .write_all(&encode_json_frame(FRAME, &ack).expect("serialisation"))
            .await
            .expect("send ack");

        let outcome = publisher.await.expect("publisher join");
        assert!(outcome.is_ok());
    }

    #[tokio::test]
    async fn publish_answers_pings_even_before_ready() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args("Halo 2");
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        let _ = read_frame(&mut server).await.expect("handshake");

        // Requirement 6.8 applies at every protocol stage, pre-READY included.
        server
            .write_all(&encode_frame(PING, b"pre-ready"))
            .await
            .expect("send early PING");
        let (pong_op, pong_payload) =
            read_frame(&mut server).await.expect("pong reply");
        assert_eq!(pong_op, PONG);
        assert_eq!(pong_payload, b"pre-ready".to_vec());

        // Deliver a non-matching SET_ACTIVITY ack (wrong nonce): the loop must
        // keep waiting rather than resolving (Requirement 6.3 nonce match).
        let stranger = serde_json::json!({"cmd":"SET_ACTIVITY","nonce":"not-ours"});
        server
            .write_all(&encode_json_frame(FRAME, &stranger).expect("serialisation"))
            .await
            .expect("send stranger ack");

        let ready = serde_json::json!({"cmd":"DISPATCH","evt":"READY","data":{}});
        server
            .write_all(&encode_json_frame(FRAME, &ready).expect("serialisation"))
            .await
            .expect("send READY");

        let (_opcode, payload) =
            read_frame(&mut server).await.expect("set activity frame");
        let set: serde_json::Value =
            serde_json::from_slice(&payload).expect("command JSON");
        let nonce = set["nonce"].as_str().expect("nonce").to_string();

        let ack = serde_json::json!({"cmd":"SET_ACTIVITY","nonce":nonce});
        server
            .write_all(&encode_json_frame(FRAME, &ack).expect("serialisation"))
            .await
            .expect("send ack");

        let outcome = publisher.await.expect("publisher join");
        assert!(outcome.is_ok());
    }

    #[tokio::test]
    async fn publish_maps_close_frame_to_descriptive_error() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args("Halo 2");
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        let _ = read_frame(&mut server).await.expect("handshake");

        // Requirement 6.4: a CLOSE frame surfaces Discord's own reason.
        let close = serde_json::json!({"code": 4008, "message": "Invalid Client ID"});
        server
            .write_all(&encode_json_frame(CLOSE, &close).expect("serialisation"))
            .await
            .expect("send CLOSE");

        let err = publisher
            .await
            .expect("publisher join")
            .expect_err("CLOSE must fail the publication");
        assert!(err.to_string().contains("Invalid Client ID"), "got: {err}");
    }

    #[tokio::test]
    async fn publish_maps_error_frame_to_data_message() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args("Halo 2");
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        let _ = read_frame(&mut server).await.expect("handshake");

        let ready = serde_json::json!({"cmd":"DISPATCH","evt":"READY","data":{}});
        server
            .write_all(&encode_json_frame(FRAME, &ready).expect("serialisation"))
            .await
            .expect("send READY");

        let (_opcode, payload) =
            read_frame(&mut server).await.expect("set activity frame");
        let set: serde_json::Value =
            serde_json::from_slice(&payload).expect("command JSON");
        let nonce = set["nonce"].as_str().expect("nonce").to_string();

        // Requirement 6.4: ERROR evt replies carry data.message.
        let error = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "evt": "ERROR",
            "nonce": nonce,
            "data": {"code": 4002, "message": "No Rich Presence application found."}
        });
        server
            .write_all(&encode_json_frame(FRAME, &error).expect("serialisation"))
            .await
            .expect("send ERROR");

        let err = publisher
            .await
            .expect("publisher join")
            .expect_err("ERROR frame must fail the publication");
        assert!(
            err.to_string().contains("No Rich Presence application found."),
            "got: {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn publish_times_out_when_no_ready_dispatch_arrives() {
        // Requirement 6.7: silence past the deadline yields the staged timeout
        // message. Paused clock auto-advances, so this costs no wall time.
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args("Halo 2");
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        let _ = read_frame(&mut server).await.expect("handshake");
        // No READY ever arrives.

        let err = publisher
            .await
            .expect("publisher join")
            .expect_err("silence must time out");
        assert!(
            err.to_string()
                .contains("Discord RPC timed out waiting for the handshake."),
            "got: {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn publish_times_out_when_ack_never_arrives() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let args = sample_args("Halo 2");
        let publisher =
            tokio::spawn(async move { publish_over(client, args, &cancel).await });

        let _ = read_frame(&mut server).await.expect("handshake");
        let ready = serde_json::json!({"cmd":"DISPATCH","evt":"READY","data":{}});
        server
            .write_all(&encode_json_frame(FRAME, &ready).expect("serialisation"))
            .await
            .expect("send READY");
        let _ = read_frame(&mut server).await.expect("set activity frame");
        // No ack ever arrives.

        let err = publisher
            .await
            .expect("publisher join")
            .expect_err("missing ack must time out");
        assert!(
            err.to_string().contains(
                "Discord RPC timed out waiting for the activity acknowledgement."
            ),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn publish_discord_activity_surfaces_cancellation() {
        // Requirement 6.6: a pre-cancelled token aborts before any pipe is
        // touched (connect_to_discord fails fast on the cancelled token).
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = publish_discord_activity(sample_args("Halo 2"), &cancel)
            .await
            .expect_err("cancelled publication must error");
        assert!(err.to_string().contains("cancelled"), "got: {err}");
    }
}
