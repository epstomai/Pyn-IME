//! Command-line front end for the engine.
//!
//! - `ime-cli --jsonl [--model PATH]` serves the evaluation protocol described in
//!   `docs/eval-protocol.md`: one JSON request per line on stdin, one JSON reply per line on stdout.
//! - `ime-cli --interactive [--model PATH]` opens a REPL for interactive trial typing.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use ime_core::decoder::{decode_rich_with_user, predict_next_words, CandidateKind};
use ime_core::{ContextSegment, DecoderConfig, Engine, FuzzyRules, Model, Reranker};
use serde::Deserialize;
use serde_json::{json, Value};

/// What `--jsonl` / `--interactive` drive: the engine plus the shared model and reranker, so
/// `--rich` can call the rich (TSF / Android) decoder directly.
struct Session {
    engine: Engine,
    model: Option<Arc<Model>>,
    reranker: Option<Arc<Reranker>>,
    config: DecoderConfig,
    rich: bool,
}

impl Session {
    /// Next-word suggestions for the current context (model only: the engine keeps its learned
    /// memory private) and the time they took.
    fn predict(&self, n: usize) -> (Vec<String>, f64) {
        let Some(model) = self.model.as_deref() else {
            return (Vec::new(), 0.0);
        };
        let ctx = self.engine.context_text();
        let started = Instant::now();
        let words = predict_next_words(model, &ctx, None, n);
        (words, started.elapsed().as_secs_f64() * 1000.0)
    }

    /// The rich decoder's view of `keys` in the current context, as JSON. No user memory: this is
    /// for inspecting segmentation and candidate tiers, not for learning runs.
    fn convert_rich(&self, keys: &str, n: usize) -> Value {
        let Some(model) = self.model.as_deref() else {
            return json!({"ok": true, "candidates": [], "rich": Value::Null});
        };
        let ctx = self.engine.context_text();
        let out = decode_rich_with_user(model, self.reranker.as_deref(), None, keys, &ctx, n, &self.config);
        let items: Vec<Value> = out
            .items
            .iter()
            .map(|it| {
                let kind = match it.kind {
                    CandidateKind::Full => "full",
                    CandidateKind::PrefixWord => "prefix_word",
                    CandidateKind::PrefixChar => "prefix_char",
                };
                json!({"text": it.text, "consumed": it.consumed_len, "kind": kind})
            })
            .collect();
        let candidates: Vec<&str> = out.items.iter().map(|it| it.text.as_str()).collect();
        json!({
            "ok": true,
            "candidates": candidates,
            "rich": {
                "items": items,
                "full": out.full_candidates,
                "base_top1": out.base_top1,
                "preedit": out.segmented_preedit,
                "first_char_offset": out.first_char_offset,
                "first_syllable_len": out.first_syllable_len,
            },
        })
    }
}

/// Parses `--fuzzy` values: comma-separated ids from `FuzzyRules::IDS`, `all`, or `none`.
fn parse_fuzzy_rules(value: &str) -> Result<FuzzyRules, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("all") {
        return Ok(FuzzyRules::from_ids(FuzzyRules::IDS));
    }
    if value.is_empty() || value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("off") {
        return Ok(FuzzyRules::NONE);
    }
    let mut ids = Vec::new();
    for id in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !FuzzyRules::IDS.contains(&id) {
            return Err(format!(
                "unknown fuzzy rule {id:?} (known: {}, or all)",
                FuzzyRules::IDS.join(",")
            ));
        }
        ids.push(id);
    }
    Ok(FuzzyRules::from_ids(ids))
}

fn fuzzy_label(rules: FuzzyRules) -> String {
    if rules.is_empty() {
        "关".to_owned()
    } else {
        rules.ids().collect::<Vec<_>>().join(",")
    }
}

#[derive(Deserialize)]
struct Segment {
    text: String,
    keys: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Hello,
    Reset,
    Context { segments: Vec<Segment> },
    Convert { keys: String, n: usize },
    /// Next-word suggestions for the current context (not part of the evaluation protocol).
    Predict { n: usize },
    Commit { text: String },
    Undo,
    Bye,
}

fn handle(session: &mut Session, request: Request) -> Value {
    let rich = session.rich;
    let fuzzy: Vec<&str> = session.config.fuzzy_rules.ids().collect();
    let typo = session.config.typo_correction_enabled;
    let engine = &mut session.engine;
    match request {
        Request::Hello => json!({
            "ok": true,
            "name": "ime-core",
            "version": env!("CARGO_PKG_VERSION"),
            "capabilities": {
                "context": true,
                "learn": engine.learn_config().enabled,
                "undo": true,
                "fuzzy": fuzzy,
                "typo": typo,
                "rich": rich,
            },
        }),
        Request::Reset => {
            engine.reset();
            json!({"ok": true})
        }
        Request::Context { segments } => {
            engine.set_context(
                segments
                    .into_iter()
                    .map(|seg| ContextSegment {
                        text: seg.text,
                        keys: seg.keys,
                    })
                    .collect(),
            );
            json!({"ok": true, "accepted": true})
        }
        Request::Convert { keys, n } => {
            if rich {
                session.convert_rich(&keys, n)
            } else {
                json!({"ok": true, "candidates": engine.convert(&keys, n)})
            }
        }
        Request::Predict { n } => {
            let (words, ms) = session.predict(n);
            json!({"ok": true, "words": words, "ms": ms})
        }
        Request::Commit { text } => {
            engine.commit(&text);
            json!({"ok": true, "accepted": true})
        }
        Request::Undo => json!({"ok": true, "accepted": engine.undo()}),
        Request::Bye => json!({"ok": true}),
    }
}

fn serve_jsonl(session: &mut Session) -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let (reply, done) = match serde_json::from_str::<Request>(&line) {
            Ok(request) => {
                let done = matches!(request, Request::Bye);
                (handle(session, request), done)
            }
            Err(error) => (json!({"ok": false, "error": error.to_string()}), false),
        };
        writeln!(stdout, "{reply}")?;
        stdout.flush()?;
        if done {
            break;
        }
    }
    Ok(())
}

fn print_predictions(session: &Session) {
    let (words, ms) = session.predict(8);
    if !words.is_empty() {
        println!("联想: {} ({ms:.2} ms)", words.join("  "));
    }
}

fn serve_interactive(session: &mut Session) -> io::Result<()> {
    println!("ime-cli 交互试打模式（输入拼音串转换；命令 :pick <序号> | :commit <文本> | :ctx <文本> | :fuzzy <规则|all|off> | :typo on|off | :learn | :undo | :reset | :quit）");
    println!(
        "模糊音: {} | 纠错: {}",
        fuzzy_label(session.config.fuzzy_rules),
        if session.config.typo_correction_enabled { "开" } else { "关" }
    );
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut last_cands: Vec<String> = Vec::new();

    loop {
        let ctx = session.engine.context_text();
        write!(stdout, "[上文: {ctx}]> ")?;
        stdout.flush()?;

        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let cmd = line.trim();
        if cmd.is_empty() {
            continue;
        }
        if cmd == ":quit" || cmd == ":q" {
            break;
        }
        if let Some(rest) = cmd.strip_prefix(":fuzzy") {
            match parse_fuzzy_rules(rest) {
                Ok(rules) => {
                    session.config.fuzzy_rules = rules;
                    session.engine.set_config(session.config);
                    println!("模糊音: {}", fuzzy_label(rules));
                }
                Err(msg) => println!("{msg}"),
            }
            continue;
        }
        if let Some(rest) = cmd.strip_prefix(":typo") {
            match rest.trim() {
                "on" | "1" => session.config.typo_correction_enabled = true,
                "off" | "0" => session.config.typo_correction_enabled = false,
                _ => {
                    println!("用法: :typo on|off");
                    continue;
                }
            }
            session.engine.set_config(session.config);
            println!(
                "纠错: {}",
                if session.config.typo_correction_enabled { "开" } else { "关" }
            );
            continue;
        }
        let engine = &mut session.engine;
        if cmd == ":reset" {
            engine.reset();
            last_cands.clear();
            println!("已清空上文与临时状态。");
            continue;
        }
        if cmd == ":undo" {
            let ok = engine.undo();
            println!("{}", if ok { "已撤销上一次上屏。" } else { "无可撤销上屏。" });
            continue;
        }
        if cmd == ":learn" {
            let st = engine.user_stats();
            println!(
                "自学习状态: enabled={} | steps={} | 激活词库偏好={} | 激活新词(OOV)={} | 激活长英文={} | 待晋升暂存={} | 上下文二元={}",
                engine.learn_config().enabled,
                st.total_steps,
                st.active_vocab_words,
                st.active_oov_words,
                st.active_english_words,
                st.staged_words,
                st.active_bigrams
            );
            for (word, boost, is_oov) in engine.active_user_words().into_iter().take(20) {
                let kind = if is_oov { "OOV" } else { "词库" };
                println!("  - {word} ({kind}, boost=+{boost:.2})");
            }
            for (word, eff) in engine.active_english_words().into_iter().take(20) {
                println!("  - {word} (英文, count={eff:.2})");
            }
            continue;
        }
        if let Some(rest) = cmd.strip_prefix(":ctx") {
            let text = rest.trim();
            if text.is_empty() {
                engine.set_context(Vec::new());
            } else {
                engine.set_context(vec![ContextSegment {
                    text: text.to_owned(),
                    keys: None,
                }]);
            }
            last_cands.clear();
            continue;
        }
        if let Some(rest) = cmd.strip_prefix(":commit") {
            let text = rest.trim();
            if text.is_empty() {
                println!("用法: :commit <上屏文本>");
            } else {
                engine.commit(text);
                println!("已上屏: {text}");
                last_cands.clear();
                print_predictions(session);
            }
            continue;
        }
        if let Some(rest) = cmd.strip_prefix(":pick") {
            let idx = rest.trim().parse::<usize>().ok().filter(|&n| n >= 1);
            match idx.and_then(|n| last_cands.get(n - 1).cloned()) {
                Some(picked) => {
                    engine.commit(&picked);
                    println!("已上屏: {picked}");
                    last_cands.clear();
                    print_predictions(session);
                }
                None => println!("无效候选序号，请输入 1..={}。", last_cands.len()),
            }
            continue;
        }

        let t0 = Instant::now();
        if session.rich {
            let reply = session.convert_rich(cmd, 10);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            last_cands = reply["candidates"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            println!("{} ({elapsed_ms:.2} ms)", reply["rich"]);
            continue;
        }
        last_cands = engine.convert(cmd, 10);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if last_cands.is_empty() {
            println!("（无候选，耗时 {elapsed_ms:.2} ms）");
        } else {
            for (i, cand) in last_cands.iter().enumerate() {
                print!("{}. {}  ", i + 1, cand);
            }
            println!("({elapsed_ms:.2} ms)");
        }
    }
    Ok(())
}

const USAGE: &str = "usage: ime-cli (--jsonl | --interactive | --score-candidates) [--model PATH] [--reranker PATH] [--user-dict PATH] [--no-model] [--no-reranker] [--no-learn] [--cs-ai] [--fuzzy <ids|all>] [--typo] [--rich]
  --fuzzy  fuzzy-pinyin rules, comma-separated: z_zh,c_ch,s_sh,n_l,f_h,r_l,an_ang,en_eng,in_ing,ian_iang,uan_uang (or all)
  --typo   typo correction (adjacent keys, swapped letters, one missing letter)
  --rich   convert with the rich decoder used by TSF / Android (no learning; for inspection)";

struct CliArgs {
    jsonl: bool,
    interactive: bool,
    model_path: Option<PathBuf>,
    reranker_path: Option<PathBuf>,
    user_dict_path: Option<PathBuf>,
    no_model: bool,
    no_reranker: bool,
    no_learn: bool,
    score_candidates: bool,
    rich: bool,
    ctx_arg: String,
    config: DecoderConfig,
}

fn parse_f32_arg(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<f32, String> {
    let val = args
        .next()
        .ok_or_else(|| format!("{flag} requires a float value"))?;
    val.parse::<f32>()
        .map_err(|_| format!("invalid float for {flag}: {val}"))
}

fn parse_usize_arg(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<usize, String> {
    let val = args
        .next()
        .ok_or_else(|| format!("{flag} requires an integer value"))?;
    val.parse::<usize>()
        .map_err(|_| format!("invalid integer for {flag}: {val}"))
}

fn parse_args() -> Result<CliArgs, String> {
    let mut jsonl = false;
    let mut interactive = false;
    let mut model_path: Option<PathBuf> = None;
    let mut reranker_path: Option<PathBuf> = None;
    let mut user_dict_path: Option<PathBuf> = None;
    let mut no_model = false;
    let mut no_reranker = false;
    let mut no_learn = false;
    let mut score_candidates = false;
    let mut rich = false;
    let mut ctx_arg = String::new();
    let mut config = DecoderConfig::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--jsonl" => jsonl = true,
            "--interactive" | "-i" => interactive = true,
            "--no-model" => no_model = true,
            "--no-reranker" => no_reranker = true,
            "--no-learn" => no_learn = true,
            "--cs-ai" => config.cs_ai_boost = true,
            "--score-candidates" => score_candidates = true,
            "--rich" => rich = true,
            "--typo" => config.typo_correction_enabled = true,
            "--fuzzy" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--fuzzy requires rule ids (e.g. z_zh,an_ang) or all".to_owned())?;
                config.fuzzy_rules = parse_fuzzy_rules(&value)?;
            }
            "--ctx" => {
                ctx_arg = args.next().ok_or_else(|| "--ctx requires text".to_owned())?;
            }
            "--model" => {
                let path = args
                    .next()
                    .ok_or_else(|| "--model requires a path".to_owned())?;
                model_path = Some(PathBuf::from(path));
            }
            "--reranker" => {
                let path = args
                    .next()
                    .ok_or_else(|| "--reranker requires a path".to_owned())?;
                reranker_path = Some(PathBuf::from(path));
            }
            "--user-dict" => {
                let path = args
                    .next()
                    .ok_or_else(|| "--user-dict requires a path".to_owned())?;
                user_dict_path = Some(PathBuf::from(path));
            }
            "--eos-weight" => config.eos_weight = parse_f32_arg(&mut args, "--eos-weight")?,
            "--short-eos-weight" => {
                config.short_nocontext_eos_weight = parse_f32_arg(&mut args, "--short-eos-weight")?
            }
            "--reading-weight" => {
                config.reading_weight = parse_f32_arg(&mut args, "--reading-weight")?
            }
            "--word-penalty" => config.word_penalty = parse_f32_arg(&mut args, "--word-penalty")?,
            "--abbrev-penalty" => {
                config.abbrev_penalty = parse_f32_arg(&mut args, "--abbrev-penalty")?
            }
            "--neural-weight" => {
                config.neural_weight = parse_f32_arg(&mut args, "--neural-weight")?
            }
            "--neural-eos-weight" => {
                config.neural_eos_weight = parse_f32_arg(&mut args, "--neural-eos-weight")?
            }
            "--fuzzy-penalty" => {
                config.fuzzy_penalty = parse_f32_arg(&mut args, "--fuzzy-penalty")?
            }
            "--typo-penalty" => config.typo_penalty = parse_f32_arg(&mut args, "--typo-penalty")?,
            "--rerank-top-k" => {
                config.rerank_top_k = parse_usize_arg(&mut args, "--rerank-top-k")?
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(CliArgs {
        jsonl,
        interactive,
        model_path,
        reranker_path,
        user_dict_path,
        no_model,
        no_reranker,
        no_learn,
        score_candidates,
        rich,
        ctx_arg,
        config,
    })
}

fn load_optional_reranker(cli: &CliArgs) -> io::Result<Option<ime_core::Reranker>> {
    if cli.no_model || cli.no_reranker {
        return Ok(None);
    }
    if let Some(ref path) = cli.reranker_path {
        return ime_core::Reranker::load(path).map(Some);
    }
    if let Ok(env_path) = std::env::var("IME_RERANKER_PATH") {
        if !env_path.is_empty() {
            return ime_core::Reranker::load(Path::new(&env_path)).map(Some);
        }
    }
    let default_path = Path::new("models/reranker.bin");
    if default_path.exists() {
        return ime_core::Reranker::load(default_path).map(Some);
    }
    Ok(None)
}

fn resolve_model_path(cli: &CliArgs) -> Option<PathBuf> {
    if cli.no_model {
        return None;
    }
    if let Some(ref path) = cli.model_path {
        return Some(path.clone());
    }
    if let Ok(env_path) = std::env::var("IME_MODEL_PATH") {
        if !env_path.is_empty() {
            return Some(PathBuf::from(env_path));
        }
    }
    let default_path = Path::new("models/ime_model.bin");
    default_path.exists().then(|| default_path.to_path_buf())
}

fn resolve_session(cli: &CliArgs) -> io::Result<Session> {
    let model = match resolve_model_path(cli) {
        Some(path) => Some(Arc::new(Model::load(&path)?)),
        None => None,
    };
    let mut engine = match model.clone() {
        Some(model) => Engine::with_model(model),
        None => Engine::new(),
    };
    let reranker = load_optional_reranker(cli)?.map(Arc::new);
    if let Some(ref reranker) = reranker {
        engine.set_reranker(Some(reranker.clone()));
    }
    engine.set_config(cli.config);
    if cli.no_learn {
        engine.set_learning_enabled(false);
    }
    if let Some(ref path) = cli.user_dict_path {
        if path.exists() {
            engine.load_user_dict(path)?;
        }
    }
    Ok(Session {
        engine,
        model,
        reranker,
        config: cli.config,
        rich: cli.rich,
    })
}

fn main() -> io::Result<()> {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if cli.score_candidates {
        let rr = load_optional_reranker(&cli)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "reranker model not found")
        })?;
        let stdin = io::stdin();
        let cands: Vec<String> = stdin
            .lock()
            .lines()
            .map_while(Result::ok)
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect();
        let refs: Vec<&str> = cands.iter().map(String::as_str).collect();
        let scores = rr.score_candidates(&cli.ctx_arg, &refs, cli.config.neural_eos_weight);
        println!("{}", serde_json::json!({ "scores": scores }));
        return Ok(());
    }
    if !cli.jsonl && !cli.interactive {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }

    let mut session = match resolve_session(&cli) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to load model: {err}");
            std::process::exit(1);
        }
    };

    if cli.jsonl {
        serve_jsonl(&mut session)?;
    } else {
        serve_interactive(&mut session)?;
    }
    if let Some(ref path) = cli.user_dict_path {
        session.engine.save_user_dict(path)?;
    }
    Ok(())
}
