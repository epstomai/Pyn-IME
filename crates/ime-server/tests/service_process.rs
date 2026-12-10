//! End-to-end tests of the `ime-server` process over its pipe, with a private pipe name and a
//! temporary `LOCALAPPDATA`, so they never touch the user's running service or data.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ime_ipc::pipe::NamedPipeClient;
use ime_ipc::protocol::{IpcRequest, IpcResponse, ERR_MODEL_LOADING};

struct ServerProcess {
    child: Child,
    pipe: String,
    dir: PathBuf,
}

impl ServerProcess {
    fn start(tag: &str, extra_args: &[String]) -> Self {
        let dir = std::env::temp_dir().join(format!("pyn_server_it_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pipe = format!(r"\\.\pipe\PynTSF_it_{tag}_{}", std::process::id());
        let child = Command::new(env!("CARGO_BIN_EXE_ime-server"))
            .arg("--pipe")
            .arg(&pipe)
            .arg("--user-dict")
            .arg(dir.join("user_dict.tsv"))
            .args(extra_args)
            .env("LOCALAPPDATA", &dir)
            .env_remove("IME_MODEL_PATH")
            .env_remove("IME_RERANKER_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start ime-server");
        Self { child, pipe, dir }
    }

    fn request(&self, req: &IpcRequest) -> IpcResponse {
        let mut client = NamedPipeClient::connect(&self.pipe, 2000).expect("connect");
        client.set_io_timeout(Some(Duration::from_secs(60)));
        client.request(req).expect("request")
    }

    /// Pings until the pipe answers; returns the answer and how long that took.
    fn wait_for_pipe(&self, budget: Duration) -> (IpcResponse, Duration) {
        let started = Instant::now();
        loop {
            if let Ok(mut client) = NamedPipeClient::connect(&self.pipe, 50) {
                client.set_io_timeout(Some(Duration::from_secs(5)));
                if let Ok(resp) = client.request(&IpcRequest::Ping) {
                    return (resp, started.elapsed());
                }
            }
            assert!(started.elapsed() < budget, "pipe not up after {budget:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_until_loaded(&self, budget: Duration) {
        let started = Instant::now();
        while !matches!(
            self.request(&IpcRequest::Ping),
            IpcResponse::Pong {
                model_loaded: true,
                ..
            }
        ) {
            assert!(
                started.elapsed() < budget,
                "model not loaded after {budget:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.dir.join("Pyn").join("server.log")).unwrap_or_default()
    }

    /// Asks the service to stop; `true` when the process exited in time.
    fn shutdown(&mut self) -> bool {
        let _ = NamedPipeClient::connect(&self.pipe, 500).and_then(|mut client| {
            client.set_io_timeout(Some(Duration::from_secs(10)));
            client.request(&IpcRequest::Shutdown)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn model_loading() -> IpcResponse {
    IpcResponse::Error {
        message: ERR_MODEL_LOADING.into(),
    }
}

#[test]
fn pipe_answers_at_once_while_the_model_cannot_load() {
    let args = [
        "--model".to_owned(),
        r"C:\pyn-test-does-not-exist\ime_model.bin".to_owned(),
        "--no-reranker".to_owned(),
    ];
    let mut server = ServerProcess::start("nomodel", &args);
    let (pong, waited) = server.wait_for_pipe(Duration::from_secs(10));
    assert!(
        matches!(
            pong,
            IpcResponse::Pong {
                model_loaded: false,
                ..
            }
        ),
        "{pong:?}"
    );
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    let convert = IpcRequest::Convert {
        session_id: 1,
        context: "上下文内容".into(),
        keys: "zhongwenshuru".into(),
        limit: 5,
    };
    assert_eq!(server.request(&convert), model_loading());
    assert!(matches!(
        server.request(&IpcRequest::GetConfig),
        IpcResponse::Config { .. }
    ));
    assert!(matches!(
        server.request(&IpcRequest::Stats),
        IpcResponse::Stats { .. }
    ));
    // The failed attempt is logged (and retried later) while the pipe keeps answering.
    let started = Instant::now();
    while !server.log_text().contains("cannot load the model") {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(
        server.request(&IpcRequest::Ping),
        IpcResponse::Pong {
            model_loaded: false,
            ..
        }
    ));
    assert!(server.shutdown(), "the service did not exit after Shutdown");
    let log = server.log_text();
    assert!(log.contains("starting"), "{log}");
    assert!(log.contains("retrying in 30 s"), "{log}");
    assert!(
        !log.contains("zhongwenshuru") && !log.contains("上下文"),
        "{log}"
    );
}

fn repo_model() -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/ime_model.bin");
    path.is_file().then_some(path)
}

#[test]
#[ignore = "loads the 180 MB model: cargo test --release -p ime-server -- --ignored"]
fn model_loads_in_the_background_and_dictionary_requests_work() {
    let Some(model) = repo_model() else {
        eprintln!("models/ime_model.bin is missing; skipped");
        return;
    };
    let reranker = model.with_file_name("reranker.bin");
    let mut args = vec!["--model".to_owned(), model.display().to_string()];
    if reranker.is_file() {
        args.extend(["--reranker".to_owned(), reranker.display().to_string()]);
    } else {
        args.push("--no-reranker".to_owned());
    }
    let mut server = ServerProcess::start("model", &args);
    let (pong, waited) = server.wait_for_pipe(Duration::from_secs(10));
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    let convert = |keys: &str| IpcRequest::Convert {
        session_id: 9,
        context: "今天天气".into(),
        keys: keys.into(),
        limit: 5,
    };
    if matches!(
        pong,
        IpcResponse::Pong {
            model_loaded: false,
            ..
        }
    ) {
        // Normally still loading right after the start.
        let early = server.request(&convert("nihao"));
        assert!(
            early == model_loading() || matches!(early, IpcResponse::Candidates { .. }),
            "{early:?}"
        );
    }
    server.wait_until_loaded(Duration::from_secs(180));

    let IpcResponse::Candidates { candidates, .. } = server.request(&convert("nihao")) else {
        panic!("no candidates");
    };
    assert!(candidates.iter().any(|c| c == "你好"), "{candidates:?}");
    let commit = IpcRequest::Commit {
        session_id: 9,
        context: "今天天气".into(),
        keys: "nihao".into(),
        text: "你好".into(),
    };
    assert_eq!(server.request(&commit), IpcResponse::Ack { ok: true });
    assert!(matches!(
        server.request(&convert("rq")),
        IpcResponse::Candidates { .. }
    ));

    let list = IpcRequest::ListUserWords {
        query: String::new(),
        offset: 0,
        limit: 10,
    };
    assert!(matches!(
        server.request(&list),
        IpcResponse::UserWords { .. }
    ));
    let forget = IpcRequest::ForgetUserWord {
        text: "从来没学过的词".into(),
    };
    assert_eq!(server.request(&forget), IpcResponse::Ack { ok: false });
    let export = server.dir.join("export.tsv");
    let export_req = IpcRequest::ExportUserDict {
        path: export.display().to_string(),
    };
    assert_eq!(server.request(&export_req), IpcResponse::Ack { ok: true });
    assert!(export.is_file());
    let import = server.request(&IpcRequest::ImportUserDict {
        path: export.display().to_string(),
    });
    assert!(
        matches!(
            import,
            IpcResponse::ImportReport { .. } | IpcResponse::Error { .. }
        ),
        "{import:?}"
    );
    assert_eq!(
        server.request(&IpcRequest::ClearUserDict),
        IpcResponse::Ack { ok: true }
    );
    let backups = std::fs::read_dir(&server.dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("user_dict.tsv.bak-")
        })
        .count();
    assert_eq!(backups, 1);
    assert!(server.dir.join("user_dict.tsv").is_file());

    assert!(server.shutdown(), "the service did not exit after Shutdown");
    let log = server.log_text();
    assert!(log.contains("model loaded"), "{log}");
    for secret in ["nihao", "你好", "今天", "天气"] {
        assert!(!log.contains(secret), "log contains {secret}: {log}");
    }
}
