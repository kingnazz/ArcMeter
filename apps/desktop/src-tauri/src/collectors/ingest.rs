//! Incremental, checkpointed reading of provider session logs.
//!
//! Provider logs are opened read-only. A resumable checkpoint records the byte offset
//! just past the last complete (newline-terminated) record, the parser context needed
//! to interpret later records, the line count (fallback identities embed line numbers)
//! and a digest of the bytes before the offset. A resume is only attempted when the
//! file identity (inode/device), parser version and that digest still match; any
//! rotation, replacement, truncation or rewrite falls back to a reparse from the start,
//! which is safe because every persisted row is keyed by a deterministic identity
//! (insert-or-ignore / monotonic upsert), so replays never double count.

use super::{claude, codex, gemini, grok};
use crate::db::FileCheckpoint;
use crate::domain::CollectorOutput;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// Bump when the checkpoint layout (not a provider parser) changes incompatibly.
pub const CHECKPOINT_VERSION: i64 = 1;
const DIGEST_WINDOW: u64 = 4_096;
const READ_BUFFER: usize = 64 * 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub size: i64,
    pub modified_at_ms: i64,
    pub inode: Option<i64>,
    pub device: Option<i64>,
}

impl FileIdentity {
    pub fn from_metadata(metadata: &Metadata) -> Self {
        let modified_at_ms = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|value| value.as_millis() as i64)
            .unwrap_or_default();
        #[cfg(unix)]
        let (inode, device) = {
            use std::os::unix::fs::MetadataExt;
            (Some(metadata.ino() as i64), Some(metadata.dev() as i64))
        };
        #[cfg(not(unix))]
        let (inode, device) = (None, None);
        Self {
            size: metadata.len() as i64,
            modified_at_ms,
            inode,
            device,
        }
    }
}

/// Persisted parser context (`collector_state.state_json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeState {
    /// Complete lines consumed before `last_processed_offset`.
    pub lines: u64,
    /// Digest of the head and of the bytes immediately before the offset.
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<codex::CodexState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Size, mtime, identity and parser version are unchanged.
    Skip,
    /// Append-only growth: continue at the checkpoint.
    Resume { offset: u64, state: ResumeState },
    /// New file, parser upgrade, rotation, truncation, rewrite or legacy checkpoint.
    FromStart(StartReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartReason {
    New,
    ParserVersion,
    Rotated,
    Truncated,
    Rewritten,
    LegacyCheckpoint,
    NotResumable,
}

pub fn is_resumable(provider: &str) -> bool {
    matches!(provider, "codex" | "claude" | "grok")
}

/// Cheap decision that only uses metadata; a resume is still verified against the
/// prefix digest by [`read_source`] before any record is parsed.
pub fn plan(
    provider: &str,
    checkpoint: Option<&FileCheckpoint>,
    identity: &FileIdentity,
    parser_version: i64,
) -> Plan {
    let Some(checkpoint) = checkpoint else {
        return Plan::FromStart(StartReason::New);
    };
    if checkpoint.parser_version != parser_version {
        return Plan::FromStart(StartReason::ParserVersion);
    }
    let same_identity = match (checkpoint.file_inode, identity.inode) {
        (Some(stored), Some(current)) => {
            stored == current
                && match (checkpoint.file_device, identity.device) {
                    (Some(stored), Some(current)) => stored == current,
                    _ => true,
                }
        }
        _ => true,
    };
    if same_identity
        && checkpoint.file_size == identity.size
        && checkpoint.modified_at_ms == identity.modified_at_ms
    {
        return Plan::Skip;
    }
    if !same_identity {
        return Plan::FromStart(StartReason::Rotated);
    }
    if !is_resumable(provider) {
        return Plan::FromStart(StartReason::NotResumable);
    }
    if checkpoint.checkpoint_version != CHECKPOINT_VERSION {
        return Plan::FromStart(StartReason::LegacyCheckpoint);
    }
    let Ok(offset) = u64::try_from(checkpoint.last_processed_offset) else {
        return Plan::FromStart(StartReason::LegacyCheckpoint);
    };
    if identity.size < checkpoint.last_processed_offset {
        return Plan::FromStart(StartReason::Truncated);
    }
    match serde_json::from_str::<ResumeState>(&checkpoint.state_json) {
        Ok(state) if !state.digest.is_empty() => Plan::Resume { offset, state },
        _ => Plan::FromStart(StartReason::LegacyCheckpoint),
    }
}

/// Result of reading one source file (or its appended tail).
pub struct SourceRead {
    pub output: CollectorOutput,
    /// Offset just past the last complete record now persisted.
    pub offset: u64,
    pub state: ResumeState,
    pub bytes_read: u64,
    /// The plan actually executed (a resume can be demoted to a reparse).
    pub resumed: bool,
    pub start_reason: Option<StartReason>,
}

/// Digest of the first bytes of the file and of the bytes that end at `offset`.
/// Appends never change either; in-place rewrites almost always do.
pub fn prefix_digest(file: &mut File, offset: u64) -> std::io::Result<String> {
    let mut digest = Sha256::new();
    digest.update(offset.to_le_bytes());
    let head_len = offset.min(DIGEST_WINDOW);
    let mut buffer = vec![0_u8; head_len as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buffer)?;
    digest.update(&buffer);
    let tail_start = offset.saturating_sub(DIGEST_WINDOW).max(head_len);
    if tail_start < offset {
        let mut tail = vec![0_u8; (offset - tail_start) as usize];
        file.seek(SeekFrom::Start(tail_start))?;
        file.read_exact(&mut tail)?;
        digest.update(&tail);
    }
    Ok(hex::encode(digest.finalize()))
}

enum LineParser {
    Codex(codex::CodexParser),
    Claude(claude::ClaudeParser),
    Grok(grok::GrokParser),
}

impl LineParser {
    fn new(provider: &str, device_id: &str, path: &Path, state: &ResumeState) -> Option<Self> {
        match provider {
            "codex" => Some(Self::Codex(codex::CodexParser::new(
                device_id,
                state.codex.clone().unwrap_or_default(),
            ))),
            "claude" => Some(Self::Claude(claude::ClaudeParser::new(device_id))),
            "grok" => Some(Self::Grok(grok::GrokParser::for_path(device_id, path))),
            _ => None,
        }
    }

    fn feed(&mut self, line: Result<&str, ()>, record_number: usize) {
        match self {
            Self::Codex(parser) => parser.feed(line, record_number),
            Self::Claude(parser) => parser.feed(line, record_number),
            Self::Grok(parser) => parser.feed(line, record_number),
        }
    }

    fn codex_state(&self) -> Option<codex::CodexState> {
        match self {
            Self::Codex(parser) => Some(parser.state().clone()),
            _ => None,
        }
    }

    fn finish(self) -> CollectorOutput {
        match self {
            Self::Codex(parser) => parser.finish(),
            Self::Claude(parser) => parser.finish(),
            Self::Grok(parser) => parser.finish(),
        }
    }
}

fn trim_line(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

/// Reads a source according to `plan` (which must not be [`Plan::Skip`]). Only bytes
/// up to `identity.size` (the size observed when the file was stat'ed) are consumed.
pub fn read_source(
    provider: &str,
    path: &Path,
    device_id: &str,
    plan: Plan,
    identity: &FileIdentity,
) -> std::io::Result<SourceRead> {
    if !is_resumable(provider) {
        // Whole-document formats (Gemini JSON) are reparsed when they change.
        let output = match provider {
            "gemini" => gemini::parse_file(path, device_id),
            _ => CollectorOutput::default(),
        };
        let reason = match plan {
            Plan::FromStart(reason) => reason,
            _ => StartReason::NotResumable,
        };
        return Ok(SourceRead {
            output,
            offset: identity.size.max(0) as u64,
            state: ResumeState::default(),
            bytes_read: identity.size.max(0) as u64,
            resumed: false,
            start_reason: Some(reason),
        });
    }

    let mut file = File::open(path)?;
    let size = identity.size.max(0) as u64;
    let (mut offset, state, resumed, start_reason) = match plan {
        Plan::Resume { offset, state } if offset <= size => {
            if prefix_digest(&mut file, offset).ok().as_deref() == Some(state.digest.as_str()) {
                (offset, state, true, None)
            } else {
                (
                    0,
                    ResumeState::default(),
                    false,
                    Some(StartReason::Rewritten),
                )
            }
        }
        Plan::Resume { .. } => (
            0,
            ResumeState::default(),
            false,
            Some(StartReason::Truncated),
        ),
        Plan::FromStart(reason) => (0, ResumeState::default(), false, Some(reason)),
        // Callers never read skipped files; treat a stray request as a full reparse.
        Plan::Skip => (0, ResumeState::default(), false, Some(StartReason::New)),
    };

    let Some(mut parser) = LineParser::new(provider, device_id, path, &state) else {
        return Ok(SourceRead {
            output: CollectorOutput::default(),
            offset,
            state,
            bytes_read: 0,
            resumed,
            start_reason,
        });
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, (&mut file).take(size - offset));
    let mut buffer = Vec::with_capacity(4_096);
    let mut bytes_read = 0_u64;
    let mut lines = state.lines;
    let mut trailing = None;
    loop {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer)?;
        if read == 0 {
            break;
        }
        bytes_read += read as u64;
        if buffer.last() != Some(&b'\n') {
            // A record still being written. It is never checkpointed.
            trailing = Some(std::mem::take(&mut buffer));
            break;
        }
        offset += read as u64;
        lines += 1;
        let line = std::str::from_utf8(trim_line(&buffer)).map_err(|_| ());
        parser.feed(line, lines as usize);
    }
    drop(reader);

    let codex_state = parser.codex_state();
    if let Some(trailing) = trailing {
        // Writers that omit the final newline would otherwise never be counted. A
        // complete JSON value is ingested now (idempotently) but the offset stays
        // before it, so it is re-read once the line is terminated or extended.
        let text = trim_line(&trailing);
        if serde_json::from_slice::<serde_json::Value>(text).is_ok()
            && let Ok(text) = std::str::from_utf8(text)
        {
            parser.feed(Ok(text), lines as usize + 1);
        }
    }
    let digest = prefix_digest(&mut file, offset)?;
    Ok(SourceRead {
        output: parser.finish(),
        offset,
        state: ResumeState {
            lines,
            digest,
            codex: codex_state,
        },
        bytes_read,
        resumed,
        start_reason,
    })
}
