//! Length-prefixed JSON wire protocol between `ime_tsf.dll` and `ime-server.exe`.

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Old machine-wide pipe name. Clients connect to `pipe::user_pipe_name()` (per user and logon
/// session); the service still listens here, for its own session only, for TSF DLLs that were
/// loaded before an upgrade.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\PynTSF_v1";
/// Even older machine-wide name, served like [`DEFAULT_PIPE_NAME`].
pub const LEGACY_PIPE_NAME: &str = r"\\.\pipe\InputEngineTSF_v1";
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// `IpcResponse::Error` message returned for `Convert` / `SuggestEnglish` / `Commit` while the
/// server is still loading its model. Clients show a "loading" state and retry; it is not a failure.
/// `Undo` and the dictionary-management requests (`ListUserWords` ... `ImportUserDict`) answer it
/// too, because the user dictionary is loaded together with the model.
pub const ERR_MODEL_LOADING: &str = "model_loading";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Convert {
        session_id: u64,
        context: String,
        keys: String,
        limit: usize,
    },
    SuggestEnglish {
        keys: String,
        limit: usize,
    },
    Commit {
        session_id: u64,
        context: String,
        keys: String,
        text: String,
    },
    Undo {
        session_id: u64,
    },
    ResetSession {
        session_id: u64,
    },
    GetConfig,
    SetConfig {
        config: crate::config::ImeConfig,
    },
    Stats,
    Shutdown,
    /// Learned words for dictionary management, most recent first. `query` filters by substring
    /// of the text or the pinyin (empty = all); `offset` / `limit` page the filtered list.
    ListUserWords {
        #[serde(default)]
        query: String,
        #[serde(default)]
        offset: usize,
        limit: usize,
    },
    /// Forget every learned entry whose text is `text` (all readings, English case-insensitive,
    /// plus bigrams that use it). Answered with `Ack { ok: removed_any }`.
    ForgetUserWord {
        text: String,
    },
    /// Copy the user dictionary to a timestamped backup next to it, then start empty.
    /// Answered with `Ack { ok: true }` or `Error`.
    ClearUserDict,
    /// Write the user dictionary (re-importable format) to `path`. `Ack` or `Error`.
    ExportUserDict {
        path: String,
    },
    /// Merge a dictionary previously written by `ExportUserDict` from `path`.
    /// Answered with `ImportReport` or `Error`.
    ImportUserDict {
        path: String,
    },
}

/// One learned entry in `IpcResponse::UserWords`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireUserWord {
    pub text: String,
    /// Space-separated syllables for Chinese entries (`ce lve`); empty for English words.
    #[serde(default)]
    pub pinyin: String,
    /// `phrase` (boosted dictionary word), `new_word` (word the model does not know) or `english`.
    pub kind: String,
    /// Decayed usage count.
    pub count: f32,
    /// Whether the entry currently affects ranking (confirmed and not decayed away).
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCandidateKind {
    #[default]
    Full,
    PrefixWord,
    PrefixChar,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCandidate {
    pub text: String,
    pub consumed_len: usize,
    #[serde(default)]
    pub kind: WireCandidateKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        version: String,
        model_loaded: bool,
        reranker_loaded: bool,
        learning_enabled: bool,
        /// Set when the user dictionary could not be loaded cleanly at startup (backed up /
        /// read-only this run); shown by the settings app.
        #[serde(default)]
        user_dict_warning: Option<String>,
    },
    Candidates {
        candidates: Vec<String>,
        latency_ms: f32,
        #[serde(default)]
        config_revision: u64,
        #[serde(default)]
        items: Vec<WireCandidate>,
        #[serde(default)]
        segmented_preedit: Option<String>,
        #[serde(default)]
        first_char_offset: Option<usize>,
        #[serde(default)]
        first_syllable_len: usize,
    },
    Config {
        config: crate::config::ImeConfig,
        revision: u64,
    },
    Ack {
        ok: bool,
    },
    Stats {
        total_steps: u64,
        active_vocab_words: usize,
        active_oov_words: usize,
        #[serde(default)]
        active_english_words: usize,
        staged_words: usize,
        active_bigrams: usize,
        uptime_secs: u64,
    },
    Error {
        message: String,
    },
    UserWords {
        /// Number of entries matching the query (before paging).
        total: usize,
        items: Vec<WireUserWord>,
    },
    ImportReport {
        added: usize,
        merged: usize,
        skipped: usize,
    },
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json encode: {e}")))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ipc frame exceeds MAX_FRAME_BYTES",
        ));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    w.write_all(&len_bytes)?;
    w.write_all(&payload)?;
    w.flush()
}

pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid ipc frame length: {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json decode: {e}")))
}
