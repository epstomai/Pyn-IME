//! Android JNI bindings for Pyn IME (`libpyn_ime.so`).
//!
//! Every entry point runs inside `catch_unwind`: a Rust panic comes back to Kotlin as an error
//! result (and resets the composition) instead of unwinding into the JVM and killing the keyboard.

pub mod engine;

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use serde::Serialize;

use crate::engine::{
    ActionPayload, DictOpPayload, EngineSettings, InitPayload, MobileEngine, SaveState,
    StatsPayload,
};

static ENGINE: OnceLock<Mutex<Option<MobileEngine>>> = OnceLock::new();
/// Serialises dictionary file writes (background saves, clear). Always taken before the engine
/// lock, never while holding it.
static DICT_WRITE: Mutex<()> = Mutex::new(());

const PASS_THROUGH_JSON: &str = r#"{"action":"pass_through"}"#;
const EMPTY_WORDS_JSON: &str = r#"{"total":0,"items":[]}"#;

fn engine_slot() -> &'static Mutex<Option<MobileEngine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

/// Panics are caught before they can poison the lock, but a poisoned lock must never disable the
/// keyboard for the rest of the process either.
fn lock_engine() -> MutexGuard<'static, Option<MobileEngine>> {
    engine_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_dict_writes() -> MutexGuard<'static, ()> {
    DICT_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    format!("engine panic: {detail}")
}

/// Runs `f` on the loaded engine; `Ok(None)` when none is loaded. A panic inside `f` resets the
/// composition and comes back as `Err`.
fn with_engine<R>(f: impl FnOnce(&mut MobileEngine) -> R) -> Result<Option<R>, String> {
    let mut guard = lock_engine();
    let Some(eng) = guard.as_mut() else {
        return Ok(None);
    };
    match catch_unwind(AssertUnwindSafe(|| f(&mut *eng))) {
        Ok(value) => Ok(Some(value)),
        Err(payload) => {
            let _ = catch_unwind(AssertUnwindSafe(|| eng.reset_session()));
            Err(panic_message(&*payload))
        }
    }
}

fn jstr_to_rust(env: &mut JNIEnv, s: &JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(s)
        .map(|js| js.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn to_jstring(env: &mut JNIEnv, text: &str) -> jstring {
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn to_jboolean(value: bool) -> jboolean {
    if value {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

fn non_empty_path(raw: String) -> Option<PathBuf> {
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

fn json_or<T: Serialize + ?Sized>(value: &T, fallback: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| fallback.to_owned())
}

/// Outermost guard of a JNI entry point that returns a string: a panic outside the engine
/// (argument conversion, serialisation) yields `fallback()` instead of unwinding into the JVM.
fn json_call<'local>(
    env: &mut JNIEnv<'local>,
    fallback: impl FnOnce() -> String,
    f: impl FnOnce(&mut JNIEnv<'local>) -> String,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| f(&mut *env))).unwrap_or_else(|_| fallback());
    to_jstring(env, &json)
}

fn fallback_action_json(mode: &'static str, error: Option<String>) -> String {
    json_or(&ActionPayload::pass_through(mode, error), PASS_THROUGH_JSON)
}

fn panic_action_json() -> String {
    fallback_action_json("zh", Some("engine panic".to_owned()))
}

/// An engine call answering with an action. Without an engine the host handles the key itself
/// (`pass_through` in `idle_mode`); a failed call also degrades to `pass_through`, with `error`.
fn action_json(
    idle_mode: &'static str,
    f: impl FnOnce(&mut MobileEngine) -> ActionPayload,
) -> String {
    match with_engine(f) {
        Ok(Some(payload)) => json_or(&payload, PASS_THROUGH_JSON),
        Ok(None) => fallback_action_json(idle_mode, None),
        Err(err) => fallback_action_json(idle_mode, Some(err)),
    }
}

fn dict_json(result: Result<Option<DictOpPayload>, String>) -> String {
    let payload = match result {
        Ok(Some(payload)) => payload,
        Ok(None) => DictOpPayload::not_ready(),
        Err(err) => DictOpPayload {
            error: Some(err),
            ..DictOpPayload::default()
        },
    };
    json_or(&payload, r#"{"ok":false}"#)
}

fn dict_panic_json() -> String {
    dict_json(Err("engine panic".to_owned()))
}

fn init_json(result: Result<(f32, bool), String>) -> String {
    let payload = match result {
        Ok((load_ms, reranker_loaded)) => InitPayload {
            ok: true,
            load_ms,
            reranker_loaded,
            error: None,
        },
        Err(err) => InitPayload {
            ok: false,
            load_ms: 0.0,
            reranker_loaded: false,
            error: Some(err),
        },
    };
    json_or(&payload, r#"{"ok":false,"error":"serialization failed"}"#)
}

fn init_engine(model: &Path, reranker: Option<&Path>, user_dict: Option<&Path>) -> String {
    // Reuse an engine already loaded in this process (the service was recreated).
    if let Some(reranker_loaded) = lock_engine().as_ref().map(MobileEngine::has_reranker) {
        return init_json(Ok((0.0, reranker_loaded)));
    }
    let loaded = catch_unwind(AssertUnwindSafe(|| {
        MobileEngine::load(model, reranker, user_dict)
    }));
    match loaded {
        Ok(Ok((eng, load_ms))) => {
            let reranker_loaded = eng.has_reranker();
            *lock_engine() = Some(eng);
            init_json(Ok((load_ms, reranker_loaded)))
        }
        Ok(Err(err)) => init_json(Err(err)),
        Err(payload) => init_json(Err(panic_message(&*payload))),
    }
}

/// Writes the dictionary if it changed. The engine lock is held only while copying it, so the
/// file write never blocks typing.
fn save_user_dict() -> bool {
    let _writing = lock_dict_writes();
    match with_engine(MobileEngine::take_save_job) {
        Ok(Some(SaveState::Clean)) => true,
        Ok(Some(SaveState::Job(job))) => {
            let written = job.write().is_ok();
            if !written {
                let _ = with_engine(MobileEngine::mark_user_dirty);
            }
            written
        }
        _ => false,
    }
}

#[derive(Serialize)]
struct PhrasesPayload {
    ok: bool,
    count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    model_path: JString,
    reranker_path: JString,
    user_dict_path: JString,
) -> jstring {
    json_call(
        &mut env,
        || init_json(Err("engine panic during load".to_owned())),
        |env| {
            let model = PathBuf::from(jstr_to_rust(env, &model_path));
            let reranker = non_empty_path(jstr_to_rust(env, &reranker_path));
            let user_dict = non_empty_path(jstr_to_rust(env, &user_dict_path));
            init_engine(&model, reranker.as_deref(), user_dict.as_deref())
        },
    )
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeIsReady(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    to_jboolean(catch_unwind(|| lock_engine().is_some()).unwrap_or(false))
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeSetSettings(
    _env: JNIEnv,
    _class: JClass,
    use_reranker: jboolean,
    learning_enabled: jboolean,
    cs_ai_boost: jboolean,
    chinese_punct: jboolean,
) {
    let _ = catch_unwind(|| {
        with_engine(|eng| {
            eng.set_settings(
                use_reranker != JNI_FALSE,
                learning_enabled != JNI_FALSE,
                cs_ai_boost != JNI_FALSE,
                chinese_punct != JNI_FALSE,
            )
        })
    });
}

/// Applies `EngineSettings` given as JSON; false when the JSON is invalid or no engine is loaded.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeApplySettings(
    mut env: JNIEnv,
    _class: JClass,
    settings_json: JString,
) -> jboolean {
    let applied = catch_unwind(AssertUnwindSafe(|| {
        let raw = jstr_to_rust(&mut env, &settings_json);
        match serde_json::from_str::<EngineSettings>(&raw) {
            Ok(settings) => matches!(
                with_engine(|eng| eng.apply_settings(&settings)),
                Ok(Some(()))
            ),
            Err(_) => false,
        }
    }));
    to_jboolean(applied.unwrap_or(false))
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeSetMode(
    mut env: JNIEnv,
    _class: JClass,
    is_chinese: jboolean,
    context_before: JString,
) -> jstring {
    let chinese = is_chinese != JNI_FALSE;
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        let idle_mode = if chinese { "zh" } else { "en" };
        action_json(idle_mode, |eng| eng.set_mode(chinese, &ctx))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeHandleChar(
    mut env: JNIEnv,
    _class: JClass,
    code_point: jint,
    is_upper: jboolean,
    context_before: JString,
    decode: jboolean,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        match char::from_u32(code_point as u32).filter(|&ch| ch != '\0') {
            Some(ch) => action_json("en", |eng| {
                eng.handle_char_ext(ch, is_upper != JNI_FALSE, &ctx, decode != JNI_FALSE)
            }),
            None => fallback_action_json("zh", None),
        }
    })
}

/// A digit typed while composing (`v` + digits quick input, otherwise commit + digit).
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeHandleDigit(
    mut env: JNIEnv,
    _class: JClass,
    code_point: jint,
    context_before: JString,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        match char::from_u32(code_point as u32).filter(char::is_ascii_digit) {
            Some(digit) => action_json("en", |eng| eng.handle_digit(digit, &ctx)),
            None => fallback_action_json("zh", None),
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeHandleKey(
    mut env: JNIEnv,
    _class: JClass,
    key_kind: jint,
    context_before: JString,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        action_json("en", |eng| eng.handle_special_key(key_kind, &ctx))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativePickCandidate(
    mut env: JNIEnv,
    _class: JClass,
    index: jint,
    context_before: JString,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        let idx = index.max(0) as usize;
        action_json("en", |eng| eng.pick_candidate(idx, &ctx))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeCommitRaw(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    json_call(&mut env, panic_action_json, |_env| {
        action_json("en", MobileEngine::commit_raw)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeCommitWithSuffix(
    mut env: JNIEnv,
    _class: JClass,
    suffix: JString,
    context_before: JString,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let suf = jstr_to_rust(env, &suffix);
        let ctx = jstr_to_rust(env, &context_before);
        action_json("en", |eng| eng.commit_with_suffix(&suf, &ctx))
    })
}

/// The current composition, for redrawing a recreated keyboard.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeCurrentState(
    mut env: JNIEnv,
    _class: JClass,
    context_before: JString,
) -> jstring {
    json_call(&mut env, panic_action_json, |env| {
        let ctx = jstr_to_rust(env, &context_before);
        action_json("zh", |eng| eng.current_state(&ctx))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeResetSession(
    _env: JNIEnv,
    _class: JClass,
) {
    let _ = catch_unwind(|| with_engine(MobileEngine::reset_session));
}

/// Next-word suggestions for the text before the caret, as a JSON array of strings.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativePredictNext(
    mut env: JNIEnv,
    _class: JClass,
    context: JString,
    limit: jint,
) -> jstring {
    json_call(
        &mut env,
        || "[]".to_owned(),
        |env| {
            let ctx = jstr_to_rust(env, &context);
            let limit = limit.clamp(0, 32) as usize;
            match with_engine(|eng| eng.predict_next(&ctx, limit)) {
                Ok(Some(words)) => json_or(&words, "[]"),
                _ => "[]".to_owned(),
            }
        },
    )
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeSaveUserDict(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    to_jboolean(catch_unwind(save_user_dict).unwrap_or(false))
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeStats(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    json_call(
        &mut env,
        || r#"{"ready":false}"#.to_owned(),
        |_env| {
            let stats = match with_engine(|eng| eng.stats()) {
                Ok(Some(stats)) => stats,
                _ => StatsPayload::not_ready(),
            };
            json_or(&stats, r#"{"ready":false}"#)
        },
    )
}

/// (Re)loads the custom phrases file: `{"ok":true,"count":N}` or `{"ok":false,"error":...}`.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeLoadCustomPhrases(
    mut env: JNIEnv,
    _class: JClass,
    phrases_path: JString,
) -> jstring {
    json_call(
        &mut env,
        || r#"{"ok":false,"count":0}"#.to_owned(),
        |env| {
            let path = PathBuf::from(jstr_to_rust(env, &phrases_path));
            let (count, error) = match with_engine(|eng| eng.load_custom_phrases(&path)) {
                Ok(Some(Ok(count))) => (Some(count), None),
                Ok(Some(Err(err))) => (None, Some(err.to_string())),
                Ok(None) => (None, Some("engine not loaded".to_owned())),
                Err(err) => (None, Some(err)),
            };
            let payload = PhrasesPayload {
                ok: count.is_some(),
                count: count.unwrap_or(0),
                error,
            };
            json_or(&payload, r#"{"ok":false,"count":0}"#)
        },
    )
}

/// Learned words for the dictionary screen: `{"total":N,"items":[...]}`.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeListUserWords(
    mut env: JNIEnv,
    _class: JClass,
    query: JString,
    offset: jint,
    limit: jint,
) -> jstring {
    json_call(
        &mut env,
        || EMPTY_WORDS_JSON.to_owned(),
        |env| {
            let q = jstr_to_rust(env, &query);
            let offset = offset.max(0) as usize;
            let limit = limit.clamp(0, 10_000) as usize;
            match with_engine(|eng| eng.list_user_words(&q, offset, limit)) {
                Ok(Some(words)) => json_or(&words, EMPTY_WORDS_JSON),
                _ => EMPTY_WORDS_JSON.to_owned(),
            }
        },
    )
}

/// Forgets every learned entry with this text; returns how many were removed.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeForgetUserWord(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
) -> jint {
    let removed = catch_unwind(AssertUnwindSafe(|| {
        let word = jstr_to_rust(&mut env, &text);
        with_engine(|eng| eng.forget_user_word(&word))
            .ok()
            .flatten()
            .unwrap_or(0)
    }));
    removed.unwrap_or(0).min(jint::MAX as usize) as jint
}

/// Backs the dictionary up next to itself, then starts empty.
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeClearUserDict(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    json_call(&mut env, dict_panic_json, |_env| {
        // The clear writes the file itself: no older background save may land after it.
        let _writing = lock_dict_writes();
        dict_json(with_engine(MobileEngine::clear_user_dict))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeExportUserDict(
    mut env: JNIEnv,
    _class: JClass,
    export_path: JString,
) -> jstring {
    json_call(&mut env, dict_panic_json, |env| {
        let path = PathBuf::from(jstr_to_rust(env, &export_path));
        dict_json(with_engine(|eng| eng.export_user_dict(&path)))
    })
}

#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeImportUserDict(
    mut env: JNIEnv,
    _class: JClass,
    import_path: JString,
) -> jstring {
    json_call(&mut env, dict_panic_json, |env| {
        let path = PathBuf::from(jstr_to_rust(env, &import_path));
        dict_json(with_engine(|eng| eng.import_user_dict(&path)))
    })
}

/// `[[id, label], ...]` for the fuzzy-pinyin settings (`ime_ipc::config::FUZZY_RULES`).
#[no_mangle]
pub extern "system" fn Java_com_pyn_ime_NativeEngine_nativeFuzzyRules(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    json_call(
        &mut env,
        || "[]".to_owned(),
        |_env| json_or(ime_ipc::config::FUZZY_RULES, "[]"),
    )
}
