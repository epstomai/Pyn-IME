//! Service state, background model loading and request handling.
//!
//! The pipe opens before the model is loaded. Until the background loader has installed the
//! [`Engine`] (model, reranker, and the user dictionary, which needs the model to load), requests
//! that need it answer `ERR_MODEL_LOADING`; ping, config, stats and shutdown work at once.

use std::collections::HashMap;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ime_core::decoder::{
    decode_rich_with_user, decode_with_user, CandidateKind, RichDecodeOutcome,
};
use ime_core::quick::{is_v_mode, quick_candidates, CustomPhrases, QuickCandidate, QuickOptions};
use ime_core::user_dict::LearnDelta;
use ime_core::{DecoderConfig, FuzzyRules, LearnConfig, Model, Reranker, UserMemory, UserWordView};
use ime_ipc::config::ImeConfig;
use ime_ipc::pipe::{to_wide_null, TokenSummary, INTEGRITY_MEDIUM};
use ime_ipc::protocol::{
    IpcRequest, IpcResponse, WireCandidate, WireCandidateKind, WireUserWord, ERR_MODEL_LOADING,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows_core::PCWSTR;

use crate::log::{log_error, log_info, log_warn};
use crate::phrases::{local_now, PhraseCache};

const SAVE_DEBOUNCE_SECS: u64 = 10;
const MAX_SESSIONS: usize = 64;
/// Pause between load attempts after a failure (model missing, unreadable, ...).
const MODEL_RETRY_SECS: u64 = 30;
/// Largest `ListUserWords` page; keeps answers far below `MAX_FRAME_BYTES`.
const MAX_WORDS_PAGE: usize = 500;

const MSG_INTERNAL_ERROR: &str = "输入法服务内部出错，已自动恢复，请重试";
const MSG_NOT_ALLOWED: &str = "没有权限执行这个操作";
const MSG_PATHS_NOT_ALLOWED: &str =
    "输入法服务正以管理员身份运行，为了安全不能导入或导出词库。重新登录后再试";
const MSG_DICT_READ_ONLY: &str =
    "词库文件在启动时没能正常读取，这次只能查看、不能修改。重新登录或重启电脑后再试";
const MSG_NEED_FULL_PATH: &str = "请提供完整的文件路径";

#[derive(Default)]
struct ClientSessionState {
    last_keys: String,
    last_base_top1: Option<String>,
    last_current_top1: Option<String>,
    last_delta: Option<LearnDelta>,
    /// Quick candidates offered by the last `Convert`; committing one of them is never learned.
    last_quick: Vec<String>,
    last_active_seq: u64,
}

/// Everything that needs the model; installed by the background loader.
struct Engine {
    model: Arc<Model>,
    reranker: Option<Arc<Reranker>>,
    user: UserMemory,
    /// `false` when the user dict could not be read at startup and stays in place (locked by
    /// another program, access denied, or it could not be moved aside): saving would destroy the
    /// user's data, so this run keeps learning in memory only and refuses dictionary edits.
    user_dict_writable: bool,
    /// What went wrong loading the user dict, reported by `Ping`.
    user_dict_warning: Option<String>,
}

struct ServerState {
    /// `None` while the model is loading.
    engine: Option<Engine>,
    config: ImeConfig,
    config_revision: u64,
    sessions: HashMap<u64, ClientSessionState>,
    dirty: bool,
    last_save: Instant,
    seq: u64,
}

impl ServerState {
    fn touch_session(&mut self, session_id: u64) -> &mut ClientSessionState {
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        if !self.sessions.contains_key(&session_id) && self.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest_id) = self
                .sessions
                .iter()
                .min_by_key(|(_, st)| st.last_active_seq)
                .map(|(&id, _)| id)
            {
                self.sessions.remove(&oldest_id);
            }
        }
        let sess = self.sessions.entry(session_id).or_default();
        sess.last_active_seq = seq;
        sess
    }

    /// Undo slots and cached first choices describe the dictionary as it was: drop them after
    /// the dictionary was edited or replaced.
    fn forget_session_learning(&mut self) {
        for sess in self.sessions.values_mut() {
            sess.last_delta = None;
            sess.last_base_top1 = None;
            sess.last_current_top1 = None;
        }
    }
}

/// Fixed settings of one service instance.
pub(crate) struct ServerSetup {
    pub listen_names: Vec<String>,
    pub session_id: Option<u32>,
    pub own_integrity: u32,
    pub user_dict_path: PathBuf,
    pub config_path: PathBuf,
    pub phrases_path: PathBuf,
    pub force_no_learn: bool,
    pub config: ImeConfig,
}

pub(crate) struct ServerCtx {
    /// Every pipe name this instance listens on (each is woken up at shutdown).
    pub(crate) listen_names: Vec<String>,
    /// This process's logon session: connections from other sessions are refused.
    pub(crate) session_id: Option<u32>,
    /// This process's integrity level (0 = unknown). Requests that name a file are only taken
    /// from clients at least as trusted, so an elevated service never writes files for a normal
    /// program.
    pub(crate) own_integrity: u32,
    user_dict_path: PathBuf,
    config_path: PathBuf,
    force_no_learn: bool,
    pub(crate) shutdown: AtomicBool,
    started_at: Instant,
    state: Mutex<ServerState>,
    phrases: Mutex<PhraseCache>,
    /// Serialises user-dict writes. Lock order: `state` first, then `save_lock`, never reverse.
    save_lock: Mutex<()>,
}

impl ServerCtx {
    pub(crate) fn new(setup: ServerSetup) -> Self {
        Self {
            listen_names: setup.listen_names,
            session_id: setup.session_id,
            own_integrity: setup.own_integrity,
            user_dict_path: setup.user_dict_path,
            config_path: setup.config_path,
            force_no_learn: setup.force_no_learn,
            shutdown: AtomicBool::new(false),
            started_at: Instant::now(),
            state: Mutex::new(ServerState {
                engine: None,
                config: setup.config,
                config_revision: 1,
                sessions: HashMap::new(),
                dirty: false,
                last_save: Instant::now(),
                seq: 0,
            }),
            phrases: Mutex::new(PhraseCache::new(setup.phrases_path)),
            save_lock: Mutex::new(()),
        }
    }

    /// The state lock, also after a panic poisoned it: every handler leaves the state
    /// consistent enough to go on, and `recover_after_panic` repairs the rest.
    fn lock_state(&self) -> MutexGuard<'_, ServerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn auto_check_updates(&self) -> bool {
        self.lock_state().config.auto_check_updates
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }
}

/// What a pipe client may ask for, judged from its token on the first request that needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientAccess {
    /// Dictionary management and shutdown. Refused to AppContainer and low-integrity clients:
    /// any sandboxed app that hosts the TSF DLL could otherwise read or wipe the learned words,
    /// or stop the service.
    pub manage: bool,
    /// Requests that name a file (export / import); also needs an integrity level at least the
    /// service's own.
    pub paths: bool,
}

impl ClientAccess {
    pub(crate) const NONE: Self = Self {
        manage: false,
        paths: false,
    };

    pub(crate) fn for_client(client: Option<&TokenSummary>, own_integrity: u32) -> Self {
        match client {
            Some(t) if !t.app_container && t.integrity_rid >= INTEGRITY_MEDIUM => Self {
                manage: true,
                paths: t.integrity_rid >= own_integrity,
            },
            _ => Self::NONE,
        }
    }
}

/// Request name for logs (never the request's content).
pub(crate) fn request_name(req: &IpcRequest) -> &'static str {
    match req {
        IpcRequest::Ping => "ping",
        IpcRequest::Convert { .. } => "convert",
        IpcRequest::SuggestEnglish { .. } => "suggest_english",
        IpcRequest::Commit { .. } => "commit",
        IpcRequest::Undo { .. } => "undo",
        IpcRequest::ResetSession { .. } => "reset_session",
        IpcRequest::GetConfig => "get_config",
        IpcRequest::SetConfig { .. } => "set_config",
        IpcRequest::Stats => "stats",
        IpcRequest::Shutdown => "shutdown",
        IpcRequest::ListUserWords { .. } => "list_user_words",
        IpcRequest::ForgetUserWord { .. } => "forget_user_word",
        IpcRequest::ClearUserDict => "clear_user_dict",
        IpcRequest::ExportUserDict { .. } => "export_user_dict",
        IpcRequest::ImportUserDict { .. } => "import_user_dict",
    }
}

/// Requests that need [`ClientAccess::manage`].
pub(crate) fn needs_manage_access(req: &IpcRequest) -> bool {
    matches!(
        req,
        IpcRequest::Shutdown
            | IpcRequest::ListUserWords { .. }
            | IpcRequest::ClearUserDict
            | IpcRequest::ExportUserDict { .. }
            | IpcRequest::ImportUserDict { .. }
    )
}

/// What a request touches, for repairs after a panic.
#[derive(Debug, Clone, Copy)]
struct RequestScope {
    name: &'static str,
    session: Option<u64>,
    edits_dictionary: bool,
}

impl RequestScope {
    fn of(req: &IpcRequest) -> Self {
        let session = match req {
            IpcRequest::Convert { session_id, .. }
            | IpcRequest::Commit { session_id, .. }
            | IpcRequest::Undo { session_id }
            | IpcRequest::ResetSession { session_id } => Some(*session_id),
            _ => None,
        };
        Self {
            name: request_name(req),
            session,
            edits_dictionary: matches!(
                req,
                IpcRequest::Commit { .. }
                    | IpcRequest::Undo { .. }
                    | IpcRequest::ResetSession { .. }
                    | IpcRequest::ForgetUserWord { .. }
                    | IpcRequest::ClearUserDict
                    | IpcRequest::ImportUserDict { .. }
            ),
        }
    }
}

/// Handles one request. A panic is caught and logged, whatever it may have left half-updated is
/// repaired (see [`recover_after_panic`]), and the client gets an error instead of the service
/// failing every later request.
pub(crate) fn dispatch(ctx: &ServerCtx, req: IpcRequest, access: ClientAccess) -> IpcResponse {
    let scope = RequestScope::of(&req);
    guarded(ctx, scope, || handle_request(ctx, req, access))
}

fn guarded(
    ctx: &ServerCtx,
    scope: RequestScope,
    handler: impl FnOnce() -> IpcResponse,
) -> IpcResponse {
    match catch_unwind(AssertUnwindSafe(handler)) {
        Ok(resp) => resp,
        Err(_) => {
            let reloaded = catch_unwind(AssertUnwindSafe(|| recover_after_panic(ctx, scope)))
                .unwrap_or_else(|_| {
                    log_error!("repairing the state after the panic failed as well");
                    false
                });
            log_error!(
                "request '{}' panicked; reset its session state{}",
                scope.name,
                if reloaded {
                    " and reloaded the user dictionary from disk"
                } else {
                    ""
                }
            );
            error(MSG_INTERNAL_ERROR)
        }
    }
}

/// Repairs what a panicking request may have left half-done. The session's decode cache, undo
/// slot and quick candidates are dropped (the next keystroke rebuilds them). If the request was
/// changing the learned dictionary, the in-memory copy is replaced by the last saved file:
/// losing at most ~10 s of learning beats keeping (and later saving) indexes that may disagree.
/// Without a saved copy, or in read-only mode, the memory stays as it is. Returns whether the
/// dictionary was reloaded.
fn recover_after_panic(ctx: &ServerCtx, scope: RequestScope) -> bool {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    if let Some(id) = scope.session {
        st.sessions.remove(&id);
    }
    let mut reloaded = false;
    if scope.edits_dictionary {
        st.forget_session_learning();
        if let Some(engine) = st.engine.as_mut() {
            if engine.user_dict_writable && ctx.user_dict_path.exists() {
                match UserMemory::load(&ctx.user_dict_path, &engine.model, engine.user.config()) {
                    Ok(mut user) => {
                        user.set_recording_paused(engine.user.recording_paused());
                        engine.user = user;
                        st.dirty = false;
                        reloaded = true;
                    }
                    Err(err) => {
                        log_warn!("could not reload the user dictionary after a panic: {err}")
                    }
                }
            }
        }
    }
    drop(guard);
    ctx.state.clear_poison();
    reloaded
}

fn handle_request(ctx: &ServerCtx, req: IpcRequest, access: ClientAccess) -> IpcResponse {
    if needs_manage_access(&req) && !access.manage {
        return error(MSG_NOT_ALLOWED);
    }
    match req {
        IpcRequest::Ping => ping(ctx),
        IpcRequest::Convert {
            session_id,
            context,
            keys,
            limit,
        } => convert(ctx, session_id, &context, keys, limit),
        IpcRequest::SuggestEnglish { keys, limit } => suggest_english(ctx, &keys, limit),
        IpcRequest::Commit {
            session_id,
            context,
            keys,
            text,
        } => commit(ctx, session_id, &context, keys, &text),
        IpcRequest::Undo { session_id } => undo(ctx, session_id),
        IpcRequest::ResetSession { session_id } => reset_session(ctx, session_id),
        IpcRequest::GetConfig => {
            let st = ctx.lock_state();
            IpcResponse::Config {
                config: st.config.clone(),
                revision: st.config_revision,
            }
        }
        IpcRequest::SetConfig { config } => set_config(ctx, config),
        IpcRequest::Stats => stats(ctx),
        IpcRequest::Shutdown => {
            log_info!("shutdown requested");
            ctx.shutdown.store(true, Ordering::SeqCst);
            flush_user_dict(ctx, true);
            IpcResponse::Ack { ok: true }
        }
        IpcRequest::ListUserWords {
            query,
            offset,
            limit,
        } => list_user_words(ctx, &query, offset, limit),
        IpcRequest::ForgetUserWord { text } => forget_user_word(ctx, &text),
        IpcRequest::ClearUserDict => clear_user_dict(ctx),
        IpcRequest::ExportUserDict { path } if access.paths => export_user_dict(ctx, &path),
        IpcRequest::ImportUserDict { path } if access.paths => import_user_dict(ctx, &path),
        IpcRequest::ExportUserDict { .. } | IpcRequest::ImportUserDict { .. } => {
            error(MSG_PATHS_NOT_ALLOWED)
        }
    }
}

fn error(message: impl Into<String>) -> IpcResponse {
    IpcResponse::Error {
        message: message.into(),
    }
}

fn model_loading() -> IpcResponse {
    error(ERR_MODEL_LOADING)
}

fn decoder_config(config: &ImeConfig) -> DecoderConfig {
    DecoderConfig {
        fuzzy_rules: FuzzyRules::from_ids(config.fuzzy_rules.iter().map(String::as_str)),
        typo_correction_enabled: config.typo_correction,
        cs_ai_boost: config.cs_ai_boost,
        ..DecoderConfig::default()
    }
}

fn quick_options(config: &ImeConfig) -> QuickOptions {
    QuickOptions {
        builtin: config.quick_input,
        phrases: config.custom_phrases,
    }
}

fn apply_learning_config(user: &mut UserMemory, config: &ImeConfig, force_no_learn: bool) {
    if !force_no_learn {
        user.set_enabled(config.learning_enabled);
    }
    user.set_recording_paused(config.learning_paused);
}

fn ping(ctx: &ServerCtx) -> IpcResponse {
    let st = ctx.lock_state();
    let (model_loaded, reranker_loaded, learning_enabled, user_dict_warning) =
        match st.engine.as_ref() {
            Some(engine) => (
                true,
                engine.reranker.is_some(),
                engine.user.config().enabled,
                engine.user_dict_warning.clone(),
            ),
            None => (
                false,
                false,
                !ctx.force_no_learn && st.config.learning_enabled,
                None,
            ),
        };
    IpcResponse::Pong {
        version: ime_ipc::updater::CURRENT_VERSION.to_owned(),
        model_loaded,
        reranker_loaded,
        learning_enabled,
        user_dict_warning,
    }
}

fn convert(
    ctx: &ServerCtx,
    session_id: u64,
    context: &str,
    keys: String,
    limit: usize,
) -> IpcResponse {
    let started = Instant::now();
    let (dcfg, quick_opts) = {
        let st = ctx.lock_state();
        if st.engine.is_none() {
            return model_loading();
        }
        (decoder_config(&st.config), quick_options(&st.config))
    };
    // Quick candidates only depend on the keys, the clock and the phrase file: work them out
    // before taking the state lock.
    let quick = if quick_opts.builtin || quick_opts.phrases {
        let phrases = if quick_opts.phrases {
            ctx.phrases
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .current()
        } else {
            Arc::new(CustomPhrases::default())
        };
        quick_candidates(&keys, &local_now(), &phrases, quick_opts)
    } else {
        Vec::new()
    };
    // `v` + digits is quick-input syntax the decoder has nothing for.
    let v_mode = quick_opts.builtin && is_v_mode(&keys);

    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let Some(engine) = st.engine.as_ref() else {
        return model_loading();
    };
    let outcome = if v_mode {
        RichDecodeOutcome {
            segmented_preedit: keys.clone(),
            ..RichDecodeOutcome::default()
        }
    } else {
        decode_rich_with_user(
            &engine.model,
            engine.reranker.as_deref(),
            Some(&engine.user),
            &keys,
            context,
            limit,
            &dcfg,
        )
    };
    // Keep legacy `candidates` strictly full-span so pre-segment-locking TSF DLLs still loaded
    // in long-running apps never receive partial prefix items that would commit early and drop
    // trailing pinyin. Rich clients (>= 118d896) read `items`.
    let mut candidates: Vec<String> = if !outcome.full_candidates.is_empty() {
        outcome.full_candidates
    } else {
        outcome
            .items
            .iter()
            .filter(|it| it.kind == CandidateKind::Full)
            .map(|it| it.text.clone())
            .collect()
    };
    let mut items: Vec<WireCandidate> = outcome
        .items
        .into_iter()
        .map(|it| WireCandidate {
            text: it.text,
            consumed_len: it.consumed_len,
            kind: match it.kind {
                CandidateKind::Full => WireCandidateKind::Full,
                CandidateKind::PrefixWord => WireCandidateKind::PrefixWord,
                CandidateKind::PrefixChar => WireCandidateKind::PrefixChar,
            },
        })
        .collect();
    // Learning compares a commit with the decoder's own first choice, never a quick candidate.
    let engine_top1 = candidates.first().cloned();
    let offered_quick = merge_quick_candidates(&mut candidates, &mut items, quick, keys.len());
    let config_revision = st.config_revision;
    let sess = st.touch_session(session_id);
    sess.last_keys = keys;
    sess.last_base_top1 = outcome.base_top1;
    sess.last_current_top1 = engine_top1;
    sess.last_quick = offered_quick;
    IpcResponse::Candidates {
        candidates,
        latency_ms: started.elapsed().as_secs_f32() * 1000.0,
        config_revision,
        items,
        segmented_preedit: Some(outcome.segmented_preedit),
        first_char_offset: outcome.first_char_offset,
        first_syllable_len: outcome.first_syllable_len,
    }
}

/// Puts quick candidates at their slots in both candidate lists (full span, `Full` kind),
/// skipping texts that are already offered. Returns the texts actually inserted.
fn merge_quick_candidates(
    candidates: &mut Vec<String>,
    items: &mut Vec<WireCandidate>,
    mut quick: Vec<QuickCandidate>,
    keys_len: usize,
) -> Vec<String> {
    // Ascending slots, so that each candidate lands exactly at its position.
    quick.sort_by_key(|q| q.position);
    let mut inserted = Vec::new();
    for q in quick {
        if q.text.is_empty()
            || candidates.contains(&q.text)
            || items.iter().any(|it| it.text == q.text)
        {
            continue;
        }
        candidates.insert(q.position.min(candidates.len()), q.text.clone());
        items.insert(
            q.position.min(items.len()),
            WireCandidate {
                text: q.text.clone(),
                consumed_len: keys_len,
                kind: WireCandidateKind::Full,
            },
        );
        inserted.push(q.text);
    }
    inserted
}

fn suggest_english(ctx: &ServerCtx, keys: &str, limit: usize) -> IpcResponse {
    let started = Instant::now();
    let st = ctx.lock_state();
    let Some(engine) = st.engine.as_ref() else {
        return model_loading();
    };
    let learned = engine.user.suggest_english_words(keys, limit);
    let candidates =
        ime_ipc::english::suggest_english_candidates_with_learned(keys, &learned, limit);
    IpcResponse::Candidates {
        candidates,
        latency_ms: started.elapsed().as_secs_f32() * 1000.0,
        config_revision: st.config_revision,
        items: Vec::new(),
        segmented_preedit: None,
        first_char_offset: None,
        first_syllable_len: 0,
    }
}

fn commit(
    ctx: &ServerCtx,
    session_id: u64,
    context: &str,
    keys: String,
    text: &str,
) -> IpcResponse {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    if st.engine.is_none() {
        return model_loading();
    }
    let quick_commit = st
        .sessions
        .get(&session_id)
        .is_some_and(|sess| sess.last_quick.iter().any(|q| q == text));
    if quick_commit {
        // Dates, numbers and the user's own phrases are never learned. The commit still ends a
        // run of single characters that was being assembled into a new word.
        if let Some(engine) = st.engine.as_mut() {
            engine.user.flush_compose_run(&engine.model);
        }
        let sess = st.touch_session(session_id);
        sess.last_keys.clear();
        sess.last_base_top1 = None;
        sess.last_current_top1 = None;
        sess.last_delta = None;
        sess.last_quick.clear();
        st.dirty = true;
        drop(guard);
        flush_user_dict(ctx, false);
        return IpcResponse::Ack { ok: true };
    }

    let (base_top1, cur_top1) = if text.is_ascii() {
        let sess = st.touch_session(session_id);
        sess.last_base_top1 = None;
        sess.last_current_top1 = None;
        (None, None)
    } else {
        let (base_top1, cur_top1) = {
            let sess = st.touch_session(session_id);
            if sess.last_keys == keys && !keys.is_empty() {
                (sess.last_base_top1.take(), sess.last_current_top1.take())
            } else {
                (None, None)
            }
        };
        match st.engine.as_ref() {
            Some(engine) if base_top1.is_none() && !keys.is_empty() => {
                let outcome = decode_with_user(
                    &engine.model,
                    engine.reranker.as_deref(),
                    Some(&engine.user),
                    &keys,
                    context,
                    10,
                    &decoder_config(&st.config),
                );
                (outcome.base_top1, outcome.candidates.first().cloned())
            }
            _ => (base_top1, cur_top1),
        }
    };

    let Some(engine) = st.engine.as_mut() else {
        return model_loading();
    };
    let delta = engine.user.record_commit(
        &engine.model,
        &keys,
        text,
        context,
        base_top1.as_deref(),
        cur_top1.as_deref(),
    );
    let sess = st.touch_session(session_id);
    sess.last_keys.clear();
    sess.last_quick.clear();
    sess.last_delta = Some(delta);
    st.dirty = true;
    drop(guard);
    flush_user_dict(ctx, false);
    IpcResponse::Ack { ok: true }
}

fn undo(ctx: &ServerCtx, session_id: u64) -> IpcResponse {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    if st.engine.is_none() {
        return model_loading();
    }
    let delta = st.touch_session(session_id).last_delta.take();
    let ok = match (delta, st.engine.as_mut()) {
        (Some(delta), Some(engine)) => {
            engine.user.undo_commit(delta);
            st.dirty = true;
            true
        }
        _ => false,
    };
    drop(guard);
    if ok {
        flush_user_dict(ctx, false);
    }
    IpcResponse::Ack { ok }
}

fn reset_session(ctx: &ServerCtx, session_id: u64) -> IpcResponse {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    if let Some(engine) = st.engine.as_mut() {
        engine.user.flush_compose_run(&engine.model);
    }
    let sess = st.touch_session(session_id);
    sess.last_keys.clear();
    sess.last_base_top1 = None;
    sess.last_current_top1 = None;
    sess.last_delta = None;
    sess.last_quick.clear();
    IpcResponse::Ack { ok: true }
}

fn set_config(ctx: &ServerCtx, config: ImeConfig) -> IpcResponse {
    let norm = config.normalized();
    if let Err(err) = norm.save_atomic(&ctx.config_path) {
        log_warn!("saving the config failed: {err}");
        return error(format!("save config failed: {err}"));
    }
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let changed = changed_config_fields(&st.config, &norm);
    st.config = norm.clone();
    st.config_revision = st.config_revision.saturating_add(1);
    if let Some(engine) = st.engine.as_mut() {
        apply_learning_config(&mut engine.user, &norm, ctx.force_no_learn);
    }
    let revision = st.config_revision;
    drop(guard);
    if !changed.is_empty() {
        log_info!("config changed: {}", changed.join(", "));
    }
    IpcResponse::Config {
        config: norm,
        revision,
    }
}

/// Names of the config fields whose values differ (values are not logged).
fn changed_config_fields(old: &ImeConfig, new: &ImeConfig) -> Vec<String> {
    match (serde_json::to_value(old), serde_json::to_value(new)) {
        (Ok(serde_json::Value::Object(old)), Ok(serde_json::Value::Object(new))) => new
            .iter()
            .filter(|(key, value)| old.get(key.as_str()) != Some(*value))
            .map(|(key, _)| key.clone())
            .collect(),
        _ => Vec::new(),
    }
}

fn stats(ctx: &ServerCtx) -> IpcResponse {
    let st = ctx.lock_state();
    let u = st
        .engine
        .as_ref()
        .map(|engine| engine.user.stats())
        .unwrap_or_default();
    IpcResponse::Stats {
        total_steps: u.total_steps,
        active_vocab_words: u.active_vocab_words,
        active_oov_words: u.active_oov_words,
        active_english_words: u.active_english_words,
        staged_words: u.staged_words,
        active_bigrams: u.active_bigrams,
        uptime_secs: ctx.started_at.elapsed().as_secs(),
    }
}

fn list_user_words(ctx: &ServerCtx, query: &str, offset: usize, limit: usize) -> IpcResponse {
    let words = match ctx.lock_state().engine.as_ref() {
        Some(engine) => engine.user.list_words(),
        None => return model_loading(),
    };
    let query = WordQuery::new(query);
    let matching: Vec<UserWordView> = words.into_iter().filter(|w| query.matches(w)).collect();
    let total = matching.len();
    let items = matching
        .into_iter()
        .skip(offset)
        .take(limit.min(MAX_WORDS_PAGE))
        .map(|w| WireUserWord {
            text: w.text,
            pinyin: w.pinyin,
            kind: w.kind.as_str().to_owned(),
            count: w.count,
            active: w.active,
        })
        .collect();
    IpcResponse::UserWords { total, items }
}

/// Case-insensitive substring filter on a word's text or pinyin; the pinyin also matches
/// without the spaces between syllables, so `celve` finds `ce lve`.
struct WordQuery {
    text: String,
    compact: String,
}

impl WordQuery {
    fn new(query: &str) -> Self {
        let text = query.trim().to_lowercase();
        let compact = text.split_whitespace().collect();
        Self { text, compact }
    }

    fn matches(&self, word: &UserWordView) -> bool {
        self.matches_parts(&word.text, &word.pinyin)
    }

    fn matches_parts(&self, text: &str, pinyin: &str) -> bool {
        if self.text.is_empty() {
            return true;
        }
        let pinyin = pinyin.to_lowercase();
        text.to_lowercase().contains(&self.text)
            || pinyin.contains(&self.text)
            || pinyin
                .split_whitespace()
                .collect::<String>()
                .contains(&self.compact)
    }
}

fn forget_user_word(ctx: &ServerCtx, text: &str) -> IpcResponse {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let Some(engine) = st.engine.as_mut() else {
        return model_loading();
    };
    if !engine.user_dict_writable {
        return error(MSG_DICT_READ_ONLY);
    }
    let removed = engine.user.forget_word(text);
    if removed == 0 {
        return IpcResponse::Ack { ok: false };
    }
    st.dirty = true;
    st.forget_session_learning();
    drop(guard);
    flush_user_dict(ctx, true);
    log_info!("forgot {removed} learned entries");
    IpcResponse::Ack { ok: true }
}

fn clear_user_dict(ctx: &ServerCtx) -> IpcResponse {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let Some(engine) = st.engine.as_mut() else {
        return model_loading();
    };
    if !engine.user_dict_writable {
        return error(MSG_DICT_READ_ONLY);
    }
    let _save = ctx.save_lock.lock().unwrap_or_else(PoisonError::into_inner);
    let path = ctx.user_dict_path.as_path();
    // The backup has to hold everything learned so far: write pending changes first.
    if st.dirty || (!path.exists() && !engine.user.is_empty()) {
        if let Err(err) = save_user_dict_atomic(&engine.user, path) {
            log_warn!("clearing the user dictionary: saving it before the backup failed: {err}");
            return error(format!("备份词库失败（{err}），没有清空"));
        }
        st.dirty = false;
        st.last_save = Instant::now();
    }
    let backup = if path.exists() {
        match backup_user_dict(path) {
            Ok(dest) => Some(dest),
            Err(err) => {
                log_warn!("clearing the user dictionary: backup failed: {err}");
                return error(format!("备份词库失败（{err}），没有清空"));
            }
        }
    } else {
        None
    };
    engine.user.clear();
    let saved = save_user_dict_atomic(&engine.user, path);
    st.forget_session_learning();
    match saved {
        Ok(()) => {
            st.dirty = false;
            st.last_save = Instant::now();
            match backup {
                Some(dest) => log_info!("user dictionary cleared; backup at {}", dest.display()),
                None => log_info!("user dictionary cleared (there was no file to back up)"),
            }
            IpcResponse::Ack { ok: true }
        }
        Err(err) => {
            st.dirty = true;
            log_warn!("user dictionary cleared in memory, but saving failed: {err}");
            error(format!("词库已清空，但写入文件失败：{err}"))
        }
    }
}

fn export_user_dict(ctx: &ServerCtx, path: &str) -> IpcResponse {
    let target = PathBuf::from(path.trim());
    if !target.is_absolute() {
        return error(MSG_NEED_FULL_PATH);
    }
    // Write from a snapshot so that typing never waits for a slow disk.
    let snapshot = match ctx.lock_state().engine.as_ref() {
        Some(engine) => engine.user.clone(),
        None => return model_loading(),
    };
    match snapshot.export_to(&target) {
        Ok(()) => {
            log_info!("user dictionary exported");
            IpcResponse::Ack { ok: true }
        }
        Err(err) => {
            log_warn!("exporting the user dictionary failed: {err}");
            error(format!("导出失败：{err}"))
        }
    }
}

fn import_user_dict(ctx: &ServerCtx, path: &str) -> IpcResponse {
    let source = PathBuf::from(path.trim());
    if !source.is_absolute() {
        return error(MSG_NEED_FULL_PATH);
    }
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let Some(engine) = st.engine.as_mut() else {
        return model_loading();
    };
    if !engine.user_dict_writable {
        return error(MSG_DICT_READ_ONLY);
    }
    let report = match engine.user.import_from(&source, &engine.model) {
        Ok(report) => report,
        Err(err) => {
            log_warn!("importing a user dictionary failed: {err}");
            return error(import_error_message(&err));
        }
    };
    if report.added + report.merged > 0 {
        st.dirty = true;
        st.forget_session_learning();
    }
    drop(guard);
    flush_user_dict(ctx, true);
    log_info!(
        "user dictionary import: {} added, {} merged, {} skipped",
        report.added,
        report.merged,
        report.skipped
    );
    IpcResponse::ImportReport {
        added: report.added,
        merged: report.merged,
        skipped: report.skipped,
    }
}

fn import_error_message(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::Unsupported => "当前版本还不支持导入词库".to_owned(),
        io::ErrorKind::NotFound => "找不到要导入的文件".to_owned(),
        io::ErrorKind::InvalidData => format!("文件内容无法识别：{err}"),
        _ => format!("导入失败：{err}"),
    }
}

/// Where the background loader looks for the model files.
pub(crate) struct ModelSource {
    pub model_path: Option<PathBuf>,
    pub reranker_path: Option<PathBuf>,
    pub no_reranker: bool,
}

/// Loads model, reranker and user dictionary on a background thread and installs them; after a
/// failure it logs the reason and tries again every `MODEL_RETRY_SECS` (until shutdown), while
/// `Ping` keeps reporting `model_loaded: false`.
pub(crate) fn spawn_model_loader(
    ctx: Arc<ServerCtx>,
    source: ModelSource,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("model-loader".to_owned())
        .spawn(move || run_model_loader(&ctx, &source))
}

fn run_model_loader(ctx: &ServerCtx, source: &ModelSource) {
    let mut attempt = 0u32;
    while !ctx.is_shutting_down() {
        attempt += 1;
        match catch_unwind(AssertUnwindSafe(|| load_engine(ctx, source))) {
            Ok(Ok((engine, needs_rewrite))) => {
                install_engine(ctx, engine, needs_rewrite);
                return;
            }
            Ok(Err(reason)) => log_error!(
                "loading failed (attempt {attempt}): {reason}; retrying in {MODEL_RETRY_SECS} s"
            ),
            Err(_) => {
                log_error!("loading panicked (attempt {attempt}); retrying in {MODEL_RETRY_SECS} s")
            }
        }
        if crate::sleep_until_shutdown(ctx, MODEL_RETRY_SECS) {
            return;
        }
    }
}

/// Loads everything that needs the model. Also returns whether the dict should be rewritten
/// at the next save (it was only partly readable).
fn load_engine(ctx: &ServerCtx, source: &ModelSource) -> Result<(Engine, bool), String> {
    let model_path =
        crate::resolve_model_path(source.model_path.clone(), "IME_MODEL_PATH", "ime_model.bin")
            .ok_or_else(|| "cannot locate ime_model.bin".to_owned())?;
    let t0 = Instant::now();
    let model = Model::load(&model_path)
        .map_err(|err| format!("cannot load the model {}: {err}", model_path.display()))?;
    log_info!(
        "model loaded from {} in {} ms",
        model_path.display(),
        t0.elapsed().as_millis()
    );
    let model = Arc::new(model);

    let reranker = if source.no_reranker {
        None
    } else if let Some(path) = crate::resolve_model_path(
        source.reranker_path.clone(),
        "IME_RERANKER_PATH",
        "reranker.bin",
    ) {
        let t0 = Instant::now();
        match Reranker::load(&path) {
            Ok(reranker) => {
                log_info!(
                    "reranker loaded from {} in {} ms",
                    path.display(),
                    t0.elapsed().as_millis()
                );
                Some(Arc::new(reranker))
            }
            Err(err) => {
                log_warn!(
                    "cannot load the reranker {}: {err}; going on without it",
                    path.display()
                );
                None
            }
        }
    } else {
        log_warn!("reranker.bin not found; going on without it");
        None
    };

    let learn_cfg = LearnConfig {
        enabled: !ctx.force_no_learn && ctx.lock_state().config.learning_enabled,
        ..LearnConfig::default()
    };
    let t0 = Instant::now();
    // Never start empty over an unreadable dict and later overwrite it: `load_or_recover` moves
    // or copies a corrupt file aside first, and forbids saving when the file has to stay put.
    let loaded = UserMemory::load_or_recover(&ctx.user_dict_path, &model, learn_cfg);
    if let Some(warning) = &loaded.warning {
        log_warn!("user dictionary: {warning}");
    }
    let counts = loaded.memory.stats();
    log_info!(
        "user dictionary loaded in {} ms: {} + {} words, {} English words, {} bigrams{}",
        t0.elapsed().as_millis(),
        counts.active_vocab_words,
        counts.active_oov_words,
        counts.active_english_words,
        counts.active_bigrams,
        if loaded.can_save {
            ""
        } else {
            " (read-only this run)"
        }
    );
    // A partially readable dict is rewritten as clean UTF-8 at the next save.
    let needs_rewrite = loaded.warning.is_some() && loaded.can_save;
    let engine = Engine {
        model,
        reranker,
        user: loaded.memory,
        user_dict_writable: loaded.can_save,
        user_dict_warning: loaded.warning,
    };
    Ok((engine, needs_rewrite))
}

fn install_engine(ctx: &ServerCtx, mut engine: Engine, needs_rewrite: bool) {
    let mut st = ctx.lock_state();
    // The settings may have changed while loading.
    apply_learning_config(&mut engine.user, &st.config, ctx.force_no_learn);
    if needs_rewrite {
        st.dirty = true;
    }
    st.engine = Some(engine);
    drop(st);
    log_info!(
        "ready, {} ms after start",
        ctx.started_at.elapsed().as_millis()
    );
}

/// Saves the user dictionary if it changed: at most every `SAVE_DEBOUNCE_SECS`, or now with
/// `force`.
pub(crate) fn flush_user_dict(ctx: &ServerCtx, force: bool) {
    let mut guard = ctx.lock_state();
    let st = &mut *guard;
    let Some(engine) = st.engine.as_ref() else {
        return;
    };
    if !engine.user_dict_writable || !st.dirty {
        return;
    }
    if !force && st.last_save.elapsed() < Duration::from_secs(SAVE_DEBOUNCE_SECS) {
        return;
    }
    // Take the save lock before letting go of the state, so this snapshot can never land on
    // disk after a newer one (for example a just-cleared dictionary).
    let save_guard = if force {
        ctx.save_lock.lock().unwrap_or_else(PoisonError::into_inner)
    } else {
        match ctx.save_lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return, // a save is running; stay dirty
        }
    };
    st.dirty = false;
    st.last_save = Instant::now();
    let snapshot = engine.user.clone();
    drop(guard);
    let result = save_user_dict_atomic(&snapshot, &ctx.user_dict_path);
    drop(save_guard);
    if let Err(err) = result {
        log_warn!("saving the user dictionary failed: {err}");
        ctx.lock_state().dirty = true;
    }
}

fn save_user_dict_atomic(user: &UserMemory, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp_path = path.with_extension("tsv.tmp");
    user.save(&tmp_path)?;
    let wide_src = to_wide_null(&tmp_path.to_string_lossy());
    let wide_dst = to_wide_null(&path.to_string_lossy());
    unsafe {
        MoveFileExW(
            PCWSTR(wide_src.as_ptr()),
            PCWSTR(wide_dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0))
}

/// Copies the dict to `<file name>.bak-<unix seconds>` next to it.
fn backup_user_dict(path: &Path) -> io::Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".bak-{secs}"));
    let dest = path.with_file_name(name);
    std::fs::copy(path, &dest)?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pyn_service_test_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_ctx(dir: &Path) -> ServerCtx {
        ServerCtx::new(ServerSetup {
            listen_names: Vec::new(),
            session_id: None,
            own_integrity: INTEGRITY_MEDIUM,
            user_dict_path: dir.join("user_dict.tsv"),
            config_path: dir.join("config.json"),
            phrases_path: dir.join("custom_phrases.txt"),
            force_no_learn: false,
            config: ImeConfig::default(),
        })
    }

    const MANAGER: ClientAccess = ClientAccess {
        manage: true,
        paths: true,
    };

    fn is_model_loading(resp: &IpcResponse) -> bool {
        matches!(resp, IpcResponse::Error { message } if message == ERR_MODEL_LOADING)
    }

    #[test]
    fn while_loading_only_requests_without_the_model_are_served() {
        let dir = test_dir("loading");
        let ctx = test_ctx(&dir);
        match dispatch(&ctx, IpcRequest::Ping, ClientAccess::NONE) {
            IpcResponse::Pong {
                model_loaded,
                reranker_loaded,
                learning_enabled,
                user_dict_warning,
                ..
            } => {
                assert!(!model_loaded);
                assert!(!reranker_loaded);
                assert!(learning_enabled);
                assert_eq!(user_dict_warning, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        let needs_model = [
            IpcRequest::Convert {
                session_id: 1,
                context: String::new(),
                keys: "nihao".into(),
                limit: 5,
            },
            IpcRequest::SuggestEnglish {
                keys: "hel".into(),
                limit: 5,
            },
            IpcRequest::Commit {
                session_id: 1,
                context: String::new(),
                keys: "nihao".into(),
                text: "你好".into(),
            },
            IpcRequest::Undo { session_id: 1 },
            IpcRequest::ListUserWords {
                query: String::new(),
                offset: 0,
                limit: 10,
            },
            IpcRequest::ForgetUserWord {
                text: "你好".into(),
            },
            IpcRequest::ClearUserDict,
            IpcRequest::ExportUserDict {
                path: dir.join("out.tsv").display().to_string(),
            },
            IpcRequest::ImportUserDict {
                path: dir.join("in.tsv").display().to_string(),
            },
        ];
        for req in needs_model {
            let name = request_name(&req);
            assert!(is_model_loading(&dispatch(&ctx, req, MANAGER)), "{name}");
        }
        assert_eq!(
            dispatch(
                &ctx,
                IpcRequest::ResetSession { session_id: 1 },
                ClientAccess::NONE
            ),
            IpcResponse::Ack { ok: true }
        );
        assert!(matches!(
            dispatch(&ctx, IpcRequest::Stats, ClientAccess::NONE),
            IpcResponse::Stats { total_steps: 0, .. }
        ));
        // No dictionary exists before the model: nothing may be written over the real file.
        flush_user_dict(&ctx, true);
        assert!(!dir.join("user_dict.tsv").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_round_trip_feeds_the_decoder_settings() {
        let dir = test_dir("config");
        let ctx = test_ctx(&dir);
        let IpcResponse::Config {
            mut config,
            revision,
        } = dispatch(&ctx, IpcRequest::GetConfig, ClientAccess::NONE)
        else {
            panic!("no config");
        };
        assert_eq!(revision, 1);
        config.learning_paused = true;
        config.typo_correction = true;
        config.fuzzy_rules = vec!["z_zh".into(), "bogus".into()];
        let IpcResponse::Config {
            config: saved,
            revision,
        } = dispatch(&ctx, IpcRequest::SetConfig { config }, ClientAccess::NONE)
        else {
            panic!("no config");
        };
        assert_eq!(revision, 2);
        assert_eq!(saved.fuzzy_rules, ["z_zh"]);
        assert_eq!(ImeConfig::load_from(&dir.join("config.json")), saved);
        let dcfg = decoder_config(&saved);
        assert!(dcfg.fuzzy_rules.contains("z_zh"));
        assert!(!dcfg.fuzzy_rules.contains("s_sh"));
        assert!(dcfg.typo_correction_enabled);
        let mut changed = changed_config_fields(&ImeConfig::default(), &saved);
        changed.sort();
        assert_eq!(
            changed,
            ["fuzzy_rules", "learning_paused", "typo_correction"]
        );
        let quick = quick_options(&saved);
        assert!(quick.builtin && quick.phrases);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sandboxed_clients_cannot_manage_the_dictionary_or_stop_the_service() {
        let dir = test_dir("access");
        let ctx = test_ctx(&dir);
        let managed = [
            IpcRequest::Shutdown,
            IpcRequest::ClearUserDict,
            IpcRequest::ListUserWords {
                query: String::new(),
                offset: 0,
                limit: 5,
            },
            IpcRequest::ExportUserDict {
                path: r"C:\x.tsv".into(),
            },
            IpcRequest::ImportUserDict {
                path: r"C:\x.tsv".into(),
            },
        ];
        for req in managed {
            assert_eq!(
                dispatch(&ctx, req, ClientAccess::NONE),
                error(MSG_NOT_ALLOWED)
            );
        }
        assert!(!ctx.is_shutting_down());
        let no_paths = ClientAccess {
            manage: true,
            paths: false,
        };
        let export = IpcRequest::ExportUserDict {
            path: r"C:\x.tsv".into(),
        };
        assert_eq!(
            dispatch(&ctx, export, no_paths),
            error(MSG_PATHS_NOT_ALLOWED)
        );
        let relative = IpcRequest::ExportUserDict {
            path: "relative.tsv".into(),
        };
        assert_eq!(dispatch(&ctx, relative, MANAGER), error(MSG_NEED_FULL_PATH));
        assert_eq!(
            dispatch(&ctx, IpcRequest::Shutdown, MANAGER),
            IpcResponse::Ack { ok: true }
        );
        assert!(ctx.is_shutting_down());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_access_follows_the_client_token() {
        let user = TokenSummary {
            user_sid: "S-1-5-21-1-2-3-1001".into(),
            session_id: 1,
            app_container: false,
            integrity_rid: INTEGRITY_MEDIUM,
            elevated_split_token: false,
        };
        assert_eq!(
            ClientAccess::for_client(Some(&user), INTEGRITY_MEDIUM),
            MANAGER
        );
        assert_eq!(
            ClientAccess::for_client(Some(&user), 0x3000),
            ClientAccess {
                manage: true,
                paths: false
            }
        );
        assert_eq!(
            ClientAccess::for_client(None, INTEGRITY_MEDIUM),
            ClientAccess::NONE
        );
        let app = TokenSummary {
            app_container: true,
            integrity_rid: 0x1000,
            ..user.clone()
        };
        assert_eq!(
            ClientAccess::for_client(Some(&app), INTEGRITY_MEDIUM),
            ClientAccess::NONE
        );
        let low = TokenSummary {
            integrity_rid: 0x1000,
            ..user
        };
        assert_eq!(
            ClientAccess::for_client(Some(&low), INTEGRITY_MEDIUM),
            ClientAccess::NONE
        );
    }

    #[test]
    fn a_panicking_request_is_answered_and_leaves_a_usable_state() {
        let dir = test_dir("panic");
        let ctx = test_ctx(&dir);
        ctx.lock_state().touch_session(7).last_keys = "nihao".into();
        let scope = RequestScope {
            name: "convert",
            session: Some(7),
            edits_dictionary: false,
        };
        let resp = guarded(&ctx, scope, || {
            let _state = ctx.state.lock().unwrap();
            panic!("simulated decoder bug");
        });
        assert_eq!(resp, error(MSG_INTERNAL_ERROR));
        assert!(!ctx.state.is_poisoned());
        assert!(!ctx.lock_state().sessions.contains_key(&7));
        assert!(matches!(
            dispatch(&ctx, IpcRequest::Ping, ClientAccess::NONE),
            IpcResponse::Pong { .. }
        ));

        // A lock poisoned anywhere else does not take the service down either.
        let poisoner = std::thread::scope(|s| {
            s.spawn(|| {
                let _state = ctx.state.lock().unwrap();
                panic!("poison the state lock");
            })
            .join()
        });
        assert!(poisoner.is_err());
        assert!(ctx.state.is_poisoned());
        assert!(matches!(
            dispatch(&ctx, IpcRequest::GetConfig, ClientAccess::NONE),
            IpcResponse::Config { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quick_candidates_take_their_slots_once() {
        let item = |text: &str, consumed_len: usize, kind: WireCandidateKind| WireCandidate {
            text: text.into(),
            consumed_len,
            kind,
        };
        let mut candidates = vec!["日期".to_owned(), "如期".to_owned()];
        let mut items = vec![
            item("日期", 2, WireCandidateKind::Full),
            item("日", 1, WireCandidateKind::PrefixChar),
        ];
        let quick = vec![
            QuickCandidate {
                text: "2026年12月9日".into(),
                position: 1,
            },
            QuickCandidate {
                text: "2026-12-09".into(),
                position: 0,
            },
            // Already offered by the decoder.
            QuickCandidate {
                text: "日期".into(),
                position: 0,
            },
            QuickCandidate {
                text: "2026-12-09".into(),
                position: 5,
            },
        ];
        let inserted = merge_quick_candidates(&mut candidates, &mut items, quick, 2);
        assert_eq!(inserted, ["2026-12-09", "2026年12月9日"]);
        assert_eq!(candidates, ["2026-12-09", "2026年12月9日", "日期", "如期"]);
        assert_eq!(
            items,
            [
                item("2026-12-09", 2, WireCandidateKind::Full),
                item("2026年12月9日", 2, WireCandidateKind::Full),
                item("日期", 2, WireCandidateKind::Full),
                item("日", 1, WireCandidateKind::PrefixChar),
            ]
        );

        let (mut candidates, mut items) = (Vec::new(), Vec::new());
        let quick = vec![QuickCandidate {
            text: "一千".into(),
            position: 3,
        }];
        assert_eq!(
            merge_quick_candidates(&mut candidates, &mut items, quick, 5),
            ["一千"]
        );
        assert_eq!(items, [item("一千", 5, WireCandidateKind::Full)]);
    }

    #[test]
    fn word_query_matches_text_or_pinyin_ignoring_case_and_spaces() {
        assert!(WordQuery::new("").matches_parts("策略", "ce lve"));
        assert!(WordQuery::new("策").matches_parts("策略", "ce lve"));
        assert!(WordQuery::new("lve").matches_parts("策略", "ce lve"));
        assert!(WordQuery::new(" CELVE ").matches_parts("策略", "ce lve"));
        assert!(WordQuery::new("ce lve").matches_parts("策略", "ce lve"));
        assert!(!WordQuery::new("zhan").matches_parts("策略", "ce lve"));
        assert!(WordQuery::new("rustl").matches_parts("RustLang", ""));
        assert!(!WordQuery::new("ce").matches_parts("RustLang", ""));
    }

    #[test]
    fn backups_sit_next_to_the_dictionary() {
        let dir = test_dir("backup");
        let path = dir.join("user_dict.tsv");
        std::fs::write(&path, "# IMEUSR01\tstep=0\n").unwrap();
        let backup = backup_user_dict(&path).unwrap();
        assert_eq!(backup.parent(), path.parent());
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("user_dict.tsv.bak-"), "{name}");
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            std::fs::read(&path).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
