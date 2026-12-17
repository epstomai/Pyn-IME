//! Shared IPC wire protocol, Win32 Named Pipe transport, and IME composing session logic.

pub mod config;
pub mod english;
#[cfg(windows)]
pub mod pipe;
pub mod protocol;
pub mod session;
pub mod updater;

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    #[cfg(windows)]
    use std::thread;

    #[cfg(windows)]
    use crate::pipe::{NamedPipeClient, NamedPipeServerInstance};
    use crate::protocol::{read_frame, write_frame, IpcRequest, IpcResponse, MAX_FRAME_BYTES};
    use crate::session::{InputMode, KeyAction, KeyEvent, KeyModifiers, SessionController};

    #[test]
    fn frame_roundtrip_and_bounds() {
        let req = IpcRequest::Convert {
            session_id: 42,
            context: "我已经吃过饭".into(),
            keys: "le".into(),
            limit: 10,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let mut cur = Cursor::new(buf);
        let decoded: IpcRequest = read_frame(&mut cur).unwrap();
        assert_eq!(decoded, req);

        // Oversized length prefix is rejected without OOM.
        let bad_len = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes();
        let mut bad_cur = Cursor::new(bad_len.to_vec());
        assert!(read_frame::<_, IpcRequest>(&mut bad_cur).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_appcontainer_dacl_roundtrip() {
        let pipe_name = format!(r"\\.\pipe\PynTSF_unit_test_{}", std::process::id());
        let server = NamedPipeServerInstance::create(&pipe_name).unwrap();
        let pipe_name_srv = pipe_name.clone();
        let handle = thread::spawn(move || {
            server.accept().unwrap();
            let mut srv = server;
            let req: IpcRequest = read_frame(&mut srv).unwrap();
            assert_eq!(req, IpcRequest::Ping);
            let resp = IpcResponse::Pong {
                version: "0.1.0".into(),
                model_loaded: true,
                reranker_loaded: true,
                learning_enabled: true,
                user_dict_warning: None,
            };
            write_frame(&mut srv, &resp).unwrap();
            let req2: IpcRequest = read_frame(&mut srv).unwrap();
            assert_eq!(req2, IpcRequest::Shutdown);
            write_frame(&mut srv, &IpcResponse::Ack { ok: true }).unwrap();
            let _ = pipe_name_srv;
        });

        let mut client = NamedPipeClient::connect(&pipe_name, 1000).unwrap();
        let pong = client.request(&IpcRequest::Ping).unwrap();
        assert_eq!(
            pong,
            IpcResponse::Pong {
                version: "0.1.0".into(),
                model_loaded: true,
                reranker_loaded: true,
                learning_enabled: true,
                user_dict_warning: None,
            }
        );
        let ack = client.request(&IpcRequest::Shutdown).unwrap();
        assert_eq!(ack, IpcResponse::Ack { ok: true });
        handle.join().unwrap();
    }

    #[test]
    fn session_composing_paging_punctuation_shift_and_undo() {
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // Typing pinyin and selecting paged candidate.
        assert!(!s.should_consume(KeyEvent::Left, none));
        assert!(!s.should_consume(KeyEvent::Right, none));
        assert!(s.should_consume(KeyEvent::Char('w'), none));
        assert_eq!(
            s.handle_key(KeyEvent::Char('w'), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(
            s.handle_key(KeyEvent::Char('o'), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        s.set_candidates(
            ["我", "喔", "窝", "握", "卧", "蜗", "沃"]
                .into_iter()
                .map(String::from)
                .collect(),
        );
        assert!(s.should_consume(KeyEvent::Left, none));
        assert!(s.should_consume(KeyEvent::Right, none));
        assert_eq!(
            s.handle_key(KeyEvent::Right, none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.current_page().3, 1);
        assert_eq!(
            s.handle_key(KeyEvent::Left, none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.current_page().3, 0);
        // Left wraps from index 0 to last candidate.
        assert_eq!(
            s.handle_key(KeyEvent::Left, none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.current_page(), (1, 2, &["蜗".into(), "沃".into()][..], 1));
        // Right wraps back to index 0.
        assert_eq!(
            s.handle_key(KeyEvent::Right, none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.current_page().3, 0);
        assert_eq!(s.current_page().1, 2);
        assert_eq!(
            s.handle_key(KeyEvent::Char('='), none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        let (page_idx, total_pages, slice, sel) = s.current_page();
        assert_eq!((page_idx, total_pages, slice, sel), (1, 2, &["蜗".into(), "沃".into()][..], 0));
        assert_eq!(
            s.handle_key(KeyEvent::Digit(2), none),
            KeyAction::Commit {
                text: "沃".into(),
                learn_keys: Some("wo".into()),
                learn_text: Some("沃".into()),
            }
        );

        // Post-commit Backspace triggers undo once, then passes through normally.
        assert!(!s.should_consume(KeyEvent::Backspace, none));
        assert!(s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));
        assert!(!s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));

        // Punctuation auto-commit separates `learn_text` from trailing Chinese punctuation.
        s.handle_key(KeyEvent::Char('w'), none);
        s.handle_key(KeyEvent::Char('o'), none);
        s.set_candidates(vec!["我".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::Char(','), none),
            KeyAction::Commit {
                text: "我，".into(),
                learn_keys: Some("wo".into()),
                learn_text: Some("我".into()),
            }
        );

        // Chinese quotes open after whitespace and close after text.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('"'), shift, Some(' ')),
            KeyAction::Commit {
                text: "“".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('"'), shift, Some('好')),
            KeyAction::Commit {
                text: "”".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // Shift+A must NOT toggle mode, while clean Shift tap toggles Chinese <-> English.
        assert_eq!(s.mode(), InputMode::Chinese);
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert!(!s.should_consume(KeyEvent::Char('a'), shift));
        s.note_test_key(KeyEvent::Char('a'), shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);
        assert_eq!(s.mode(), InputMode::Chinese);

        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::English);
        assert!(!s.should_consume(KeyEvent::Char('a'), none));

        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::Chinese);
    }

    #[test]
    fn session_mid_typing_shift_switch_camelcase_and_edge_keys() {
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // 1. Long pinyin or typo never auto-commits or locks into temp English; Backspace stays Chinese.
        for ch in "woxiangqugongyuxn".chars() {
            assert!(s.should_consume(KeyEvent::Char(ch), none));
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        assert!(s.is_composing());
        assert!(!s.is_english_composing());
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.handle_key(KeyEvent::Escape, none), KeyAction::CancelComposition);

        // Even "git" starts normal Chinese composing instead of auto-committing.
        for ch in ['g', 'i', 't'] {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        assert!(s.is_composing());
        assert_eq!(s.mode(), InputMode::Chinese);
        s.handle_key(KeyEvent::Escape, none);

        // 2. Typing mid-composition in Chinese mode + tapping Shift immediately commits raw keys and switches to English.
        for ch in ['h', 'e', 'l'] {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        s.set_candidates(vec!["喝了".into(), "和了".into()]);

        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(
            s.handle_key(KeyEvent::ShiftUp, none),
            KeyAction::Commit {
                text: "hel".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(s.mode(), InputMode::English);
        assert!(!s.is_composing());
        assert_eq!(s.keys(), "");
        // Subsequent English keys pass straight through to the application.
        assert!(!s.should_consume(KeyEvent::Char('l'), none));
        assert!(!s.should_consume(KeyEvent::Char('o'), none));

        // Tap Shift while idle to return to Chinese.
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::Chinese);

        // Chromium dropped-ShiftUp mid-composition also immediately commits raw keys and switches to English,
        // allowing the next key to pass straight through into the input box.
        for ch in ['h', 'e', 'l', 'l', 'o'] {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(
            s.consume_dropped_shift_tap(KeyEvent::Space, none),
            Some(KeyAction::Commit {
                text: "hello".into(),
                learn_keys: None,
                learn_text: None,
            })
        );
        assert_eq!(s.mode(), InputMode::English);
        assert!(!s.is_composing());
        assert!(!s.should_consume(KeyEvent::Space, none));
        assert!(!s.should_consume(KeyEvent::Char('a'), none));

        // Tap Shift to return to Chinese.
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::Chinese);

        // 3. Initial uppercase CamelCase `NiloToon` in Chinese mode enters IME from the first letter 'N'.
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert!(s.should_consume(KeyEvent::UpperChar('N'), shift));
        s.note_test_key(KeyEvent::UpperChar('N'), shift);
        assert_eq!(
            s.handle_key(KeyEvent::UpperChar('N'), shift),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert!(s.is_composing());
        assert!(s.is_english_composing());
        assert_eq!(s.keys(), "N");
        assert_eq!(s.current_page().2, &["N".to_owned()][..]);
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);
        assert_eq!(s.mode(), InputMode::Chinese);

        // Backspace on single uppercase cancels composition cleanly.
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::CancelComposition
        );
        assert!(!s.is_composing());

        // Type full `NiloToon`: stays inside composition from 'N' through 'n', Space commits "NiloToon" in Chinese mode.
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert!(s.should_consume(KeyEvent::UpperChar('N'), shift));
        s.note_test_key(KeyEvent::UpperChar('N'), shift);
        assert_eq!(
            s.handle_key(KeyEvent::UpperChar('N'), shift),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);
        for ch in ['i', 'l', 'o'] {
            assert!(s.should_consume(KeyEvent::Char(ch), none));
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition {
                    need_convert: false
                }
            );
        }
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert!(s.should_consume(KeyEvent::UpperChar('T'), shift));
        s.note_test_key(KeyEvent::UpperChar('T'), shift);
        assert_eq!(
            s.handle_key(KeyEvent::UpperChar('T'), shift),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.keys(), "NiloT");
        assert!(s.is_english_composing());
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);

        for ch in ['o', 'o', 'n'] {
            assert!(s.should_consume(KeyEvent::Char(ch), none));
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition {
                    need_convert: false
                }
            );
        }
        assert_eq!(s.keys(), "NiloToon");
        assert_eq!(s.current_page().2, &["NiloToon".to_owned()][..]);
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "NiloToon".into(),
                learn_keys: Some("NiloToon".into()),
                learn_text: Some("NiloToon".into()),
            }
        );
        assert_eq!(s.mode(), InputMode::Chinese);

        // 3b. Uppercase-started English composing in Chinese mode + solo Shift tap also immediately commits raw text and switches to English.
        s.handle_key(KeyEvent::UpperChar('N'), shift);
        for ch in ['i', 'h', 'a', 'o'] {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        assert!(s.is_english_composing());
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(
            s.handle_key(KeyEvent::ShiftUp, none),
            KeyAction::Commit {
                text: "Nihao".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(s.mode(), InputMode::English);
        assert!(!s.is_composing());
        assert_eq!(s.keys(), "");
        // Return to Chinese mode for the remaining checks.
        s.note_test_key(KeyEvent::ShiftDown, shift);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::Chinese);

        // 3c. Mid-word Shift+T during lowercase Chinese composing also keeps English composing, Backspace reverts.
        for ch in ['i', 'l', 'o'] {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        assert_eq!(
            s.handle_key(KeyEvent::UpperChar('T'), shift),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert!(s.is_english_composing());
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(!s.is_english_composing());
        s.handle_key(KeyEvent::Escape, none);

        // 3d. CapsLock (`RawChar`) passes through directly when idle and commits cleanly when composing.
        assert!(!s.should_consume(KeyEvent::RawChar('A'), none));
        assert_eq!(s.handle_key(KeyEvent::RawChar('A'), none), KeyAction::PassThrough);
        assert!(!s.is_composing());

        // 4. Composing + Digit(0) / RawChar('+') / Char('/') commit cleanly without locking English.
        for (ev, m, expected) in [
            (KeyEvent::Digit(0), none, "nilo0"),
            (KeyEvent::RawChar('+'), shift, "nilo+"),
            (KeyEvent::Char('/'), none, "nilo/"),
        ] {
            for ch in ['n', 'i', 'l', 'o'] {
                s.handle_key(KeyEvent::Char(ch), none);
            }
            assert!(s.should_consume(ev, m));
            assert_eq!(
                s.handle_key(ev, m),
                KeyAction::Commit {
                    text: expected.into(),
                    learn_keys: None,
                    learn_text: None,
                }
            );
            assert!(!s.is_composing());
            assert!(s.should_consume(KeyEvent::Char('w'), none));
            s.handle_key(KeyEvent::Escape, none);
        }

        // 4b. English-only candidates in Chinese mode (e.g. `Unity` + `6` / `2` / `1`, or lowercase
        // non-pinyin `unity` + `6`) commit `raw + digit` directly into the input box while staying
        // in Chinese mode; subsequent digits pass straight through (`Unity2022`).
        for (digit, expected) in [(6, "Unity6"), (2, "Unity2"), (1, "Unity1")] {
            s.handle_key(KeyEvent::UpperChar('U'), shift);
            for ch in ['n', 'i', 't', 'y'] {
                s.handle_key(KeyEvent::Char(ch), none);
            }
            assert_eq!(s.current_page().2, &["Unity".to_owned()][..]);
            assert_eq!(
                s.handle_key(KeyEvent::Digit(digit), none),
                KeyAction::Commit {
                    text: expected.into(),
                    learn_keys: Some(expected.into()),
                    learn_text: Some(expected.into()),
                }
            );
            assert!(!s.is_composing());
            assert_eq!(s.mode(), InputMode::Chinese);
            assert!(!s.should_consume(KeyEvent::Digit(0), none));
        }

        // Lowercase non-pinyin with empty/ASCII-only candidates also commits `unity6`.
        for ch in ['u', 'n', 'i', 't', 'y'] {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec![]);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(6), none),
            KeyAction::Commit {
                text: "unity6".into(),
                learn_keys: Some("unity6".into()),
                learn_text: Some("unity6".into()),
            }
        );
        assert!(!s.is_composing());

        // Multi-candidate English completions (`Hel` -> `["Hel", "Hello", "Help"]`): digits are
        // never selection keys there (they would swallow the digit: `Win10` -> `Win0`), so in-range
        // and out-of-range digits alike commit `raw + digit`.
        s.handle_key(KeyEvent::UpperChar('H'), shift);
        s.handle_key(KeyEvent::Char('e'), none);
        s.handle_key(KeyEvent::Char('l'), none);
        assert!(s.current_page().2.len() >= 2);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(6), none),
            KeyAction::Commit {
                text: "Hel6".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert!(!s.is_composing());

        // In-range digit with several completions (`Win` -> `Window`, `Windows`, ...) keeps the
        // digit: `Win` + `3` commits `Win3`, and the following `2` passes through -> `Win32`.
        s.handle_key(KeyEvent::UpperChar('W'), shift);
        s.handle_key(KeyEvent::Char('i'), none);
        s.handle_key(KeyEvent::Char('n'), none);
        assert!(s.current_page().2.len() >= 3);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(3), none),
            KeyAction::Commit {
                text: "Win3".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert!(!s.is_composing());
        assert!(!s.should_consume(KeyEvent::Digit(2), none));
        s.handle_key(KeyEvent::UpperChar('H'), shift);
        s.handle_key(KeyEvent::Char('e'), none);
        s.handle_key(KeyEvent::Char('l'), none);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(1), none),
            KeyAction::Commit {
                text: "Hel1".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // Chinese candidates must NOT commit raw pinyin when pressing an out-of-range digit.
        s.handle_key(KeyEvent::Char('w'), none);
        s.handle_key(KeyEvent::Char('o'), none);
        s.set_candidates(vec!["我".into(), "喔".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(6), none),
            KeyAction::ConsumedNoChange
        );
        assert!(s.is_composing());
        s.handle_key(KeyEvent::Escape, none);

        // 5. Fallback helper commits open composition cleanly and returns None when idle.
        s.handle_key(KeyEvent::Char('w'), none);
        s.handle_key(KeyEvent::Char('o'), none);
        assert_eq!(s.commit_raw_for_passthrough(), Some("wo".into()));
        assert!(!s.is_composing());
        assert_eq!(s.commit_raw_for_passthrough(), None);
    }

    #[test]
    fn backspace_after_lock_deletes_newer_keys_before_unlocking() {
        use crate::protocol::{WireCandidate, WireCandidateKind};
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        for ch in "jintiantianqi".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "今天天气".into(), consumed_len: 13, kind: WireCandidateKind::Full },
                WireCandidate { text: "今天".into(), consumed_len: 7, kind: WireCandidateKind::PrefixWord },
            ],
            Some("jin'tian'tian'qi".into()),
            None,
            3,
        );
        // Lock the prefix word `今天`, leaving `tianqi`.
        assert_eq!(
            s.handle_key(KeyEvent::Digit(2), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "今天");
        assert_eq!(s.keys(), "tianqi");

        // Keep typing, with a typo at the end.
        for ch in "hap".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        assert_eq!(s.inline_preedit(), "今天tianqihap");

        // Backspace deletes the newest letters first and keeps `今天` locked.
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "今天");
        assert_eq!(s.keys(), "tianqiha");
        s.handle_key(KeyEvent::Backspace, none);
        s.handle_key(KeyEvent::Backspace, none);
        assert_eq!(s.keys(), "tianqi");
        assert!(s.has_locked());

        // Back to the state right after locking: Backspace now undoes the lock.
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(!s.has_locked());
        assert_eq!(s.keys(), "jintiantianqi");
    }

    #[test]
    fn chat_marks_after_pinyin_keep_conversion_but_email_at_keeps_letters() {
        let mut s = SessionController::new();
        let none = KeyModifiers::default();

        // `haode` + `~` commits the conversion plus the mark and learns only the Chinese part.
        for ch in "haode".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec!["好的".into(), "号的".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::RawChar('~'), none),
            KeyAction::Commit {
                text: "好的~".into(),
                learn_keys: Some("haode".into()),
                learn_text: Some("好的".into()),
            }
        );
        assert!(!s.is_composing());

        // `#huati` + `#` -> `话题#` (the leading `#` was typed while idle).
        for ch in "huati".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec!["话题".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::RawChar('#'), none),
            KeyAction::Commit {
                text: "话题#".into(),
                learn_keys: Some("huati".into()),
                learn_text: Some("话题".into()),
            }
        );

        // `zhangsan` + `@` keeps the typed letters for e-mail addresses.
        for ch in "zhangsan".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec!["张三".into()]);
        match s.handle_key(KeyEvent::RawChar('@'), none) {
            KeyAction::Commit { text, .. } => assert_eq!(text, "zhangsan@"),
            other => panic!("unexpected action {other:?}"),
        }

        // Without a Chinese candidate (non-pinyin keys), `~` still commits the typed letters.
        for ch in "xyz".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec!["xyz".into()]);
        match s.handle_key(KeyEvent::RawChar('~'), none) {
            KeyAction::Commit { text, .. } => assert_eq!(text, "xyz~"),
            other => panic!("unexpected action {other:?}"),
        }
    }

    #[test]
    fn preserved_shift_tap_and_english_punctuation_toggle() {
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl = KeyModifiers {
            ctrl: true,
            ..Default::default()
        };
        let ctrl_shift = KeyModifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };

        // 1. Preserved Shift tap toggles Chinese <-> English even if host skipped OnTestKeyDown(VK_SHIFT).
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::Chinese);

        // With explicit ShiftDown first also toggles cleanly without double-toggling.
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::Chinese);

        // 2. Shift+N + repeated ShiftDown hold + release MUST NOT toggle mode.
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        s.note_test_key_with_repeat(KeyEvent::UpperChar('N'), shift, false);
        s.handle_key(KeyEvent::UpperChar('N'), shift);
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, true);
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert_eq!(s.mode(), InputMode::Chinese);
        s.handle_key(KeyEvent::Escape, none);

        // 3. Shift+( symbol in English/Chinese mode marks combo_used and does NOT toggle.
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        s.note_test_key_with_repeat(KeyEvent::Char('('), shift, false);
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert_eq!(s.mode(), InputMode::Chinese);
        // Subsequent solo Shift tap DOES toggle.
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::Chinese);

        // Ctrl+Shift combo rejects preserved tap.
        s.note_test_key_with_repeat(KeyEvent::Other, ctrl_shift, false);
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert_eq!(s.mode(), InputMode::Chinese);

        // Plain Ctrl+C (no Shift) must NOT swallow a subsequent solo Shift tap.
        s.note_test_key_with_repeat(KeyEvent::Char('c'), ctrl, false);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(s.take_preserved_shift_tap(), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::Chinese);

        // 4. Mid-composition preserved Shift tap in Chinese mode immediately commits raw keys and switches to English.
        for ch in ['h', 'e', 'l'] {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec!["喝了".into()]);
        assert_eq!(
            s.take_preserved_shift_tap(),
            Some(KeyAction::Commit {
                text: "hel".into(),
                learn_keys: None,
                learn_text: None,
            })
        );
        assert_eq!(s.mode(), InputMode::English);
        assert!(!s.is_composing());
        assert_eq!(s.keys(), "");
        assert_eq!(
            s.take_preserved_shift_tap(),
            Some(KeyAction::ConsumedNoChange)
        );
        assert_eq!(s.mode(), InputMode::Chinese);

        // 5. Toggle English punctuation while staying in Chinese mode.
        assert!(s.chinese_punct());
        assert!(!s.toggle_chinese_punct());
        assert!(!s.should_consume(KeyEvent::Char(','), none));
        assert!(!s.should_consume(KeyEvent::Char('('), shift));
        assert!(s.should_consume(KeyEvent::Char('w'), none));

        // Composing Chinese + comma with English punctuation commits half-width comma in order.
        s.handle_key(KeyEvent::Char('w'), none);
        s.handle_key(KeyEvent::Char('o'), none);
        s.set_candidates(vec!["我".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::Char(','), none),
            KeyAction::Commit {
                text: "我,".into(),
                learn_keys: Some("wo".into()),
                learn_text: Some("我".into()),
            }
        );

        assert!(s.toggle_chinese_punct());
        assert!(s.should_consume(KeyEvent::Char(','), none));
    }

    #[test]
    fn config_persistence_normalization_and_session_apply() {
        use crate::config::{CandidateLayout, HighlightStyle, ImeConfig, ThemeMode};

        let raw = ImeConfig {
            theme: ThemeMode::Dark,
            layout: CandidateLayout::Vertical,
            highlight_style: HighlightStyle::Inverted,
            accent_color: "#7c3aed".into(),
            font_family: "  MiSans  ".into(),
            font_size: 40,
            selected_weight: 490,
            page_size: 20,
            show_preedit_caret: false,
            show_mode_toast: false,
            default_chinese_punct: false,
            smart_english_punct: false,
            underscore_halfwidth: false,
            shift_toggle: false,
            initial_upper_english: false,
            learning_enabled: false,
            cs_ai_boost: false,
            auto_check_updates: true,
            learning_paused: true,
            fuzzy_rules: vec![
                " Z_ZH ".into(),
                "an_ang".into(),
                "bogus".into(),
                "z_zh".into(),
            ],
            typo_correction: true,
            quick_input: false,
            custom_phrases: false,
            shift_toggle_key: crate::config::ShiftToggleKey::Left,
            semicolon_quote_select: true,
            comma_period_paging: true,
        };
        let norm = raw.normalized();
        assert_eq!(norm.fuzzy_rules, vec!["an_ang".to_string(), "z_zh".to_string()]);
        assert_eq!(norm.font_family, "MiSans");
        assert_eq!(norm.accent_color, "#7C3AED");
        assert_eq!(norm.font_size, 22);
        assert_eq!(norm.selected_weight, 500);
        assert_eq!(norm.page_size, 9);

        let dir = std::env::temp_dir().join(format!("ime_cfg_test_{}", std::process::id()));
        let path = dir.join("config.json");
        norm.save_atomic(&path).unwrap();
        let loaded = ImeConfig::load_from(&path);
        assert_eq!(loaded, norm);
        let _ = std::fs::remove_dir_all(&dir);

        // Wire frame roundtrip for GetConfig / SetConfig.
        let req = IpcRequest::SetConfig { config: norm.clone() };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let mut cur = Cursor::new(buf);
        let dec: IpcRequest = read_frame(&mut cur).unwrap();
        assert_eq!(dec, req);

        // SessionController applies page_size, shift_toggle, initial_upper_english,
        // default_chinese_punct, smart_english_punct, underscore_halfwidth.
        let mut s = SessionController::new();
        s.apply_config(&norm, None);
        assert_eq!(s.page_size(), 9);
        assert!(!s.shift_toggle_enabled());
        assert!(!s.initial_upper_english());
        assert!(!s.chinese_punct());
        assert!(!s.smart_english_punct());
        assert!(!s.underscore_halfwidth());
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert!(!s.should_consume(KeyEvent::UpperChar('N'), KeyModifiers { shift: true, ..Default::default() }));

        // Updating another setting preserves ad-hoc Ctrl+. punctuation state until default_chinese_punct changes.
        assert!(s.toggle_chinese_punct());
        let mut updated = norm.clone();
        updated.font_size = 16;
        s.apply_config(&updated, Some(&norm));
        assert!(s.chinese_punct());
    }

    #[test]
    fn single_char_view_holds_only_the_single_characters() {
        use crate::protocol::{WireCandidate, WireCandidateKind};

        let item = |text: &str, consumed_len: usize, kind: WireCandidateKind| WireCandidate {
            text: text.into(),
            consumed_len,
            kind,
        };
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        for ch in "zc".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        // The decoder lists the whole-input words beyond the head after the single characters.
        s.set_rich_candidates(
            vec![
                item("支持", 2, WireCandidateKind::Full),
                item("正常", 2, WireCandidateKind::Full),
                item("在", 1, WireCandidateKind::PrefixChar),
                item("这", 1, WireCandidateKind::PrefixChar),
                item("再", 1, WireCandidateKind::PrefixChar),
                item("主持", 2, WireCandidateKind::Full),
                item("赞成", 2, WireCandidateKind::Full),
            ],
            Some("z'c".into()),
            Some(2),
            1,
        );
        assert_eq!(s.all_candidates().len(), 7);

        // Tab: the single characters and nothing else, however the view is walked.
        s.handle_key(KeyEvent::Tab, none);
        assert!(s.is_single_char_mode());
        assert_eq!(s.all_candidates(), ["在", "这", "再"]);
        let (page_idx, total_pages, page, selected) = s.current_page();
        assert_eq!((page_idx, total_pages, selected), (0, 1, 0));
        assert_eq!(page, ["在", "这", "再"]);
        for want in ["这", "再", "在"] {
            s.handle_key(KeyEvent::Down, none);
            assert_eq!(s.highlighted_candidate().as_deref(), Some(want));
        }
        s.handle_key(KeyEvent::Up, none);
        assert_eq!(s.highlighted_candidate().as_deref(), Some("再"));
        assert_eq!(s.pick_candidate(3), KeyAction::ConsumedNoChange);
        assert!(s.is_single_char_mode());

        // Tab again: the full list, the later whole-input words within reach.
        s.handle_key(KeyEvent::Tab, none);
        assert!(!s.is_single_char_mode());
        assert_eq!(s.all_candidates().len(), 7);
        assert_eq!(s.all_candidates()[5..], ["主持", "赞成"]);

        // A single character picked from the view locks its syllable as before.
        s.handle_key(KeyEvent::Tab, none);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(2), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "这");
        assert_eq!(s.keys(), "c");
    }

    #[test]
    fn session_segment_locking_brackets_tab_and_wire_compat() {
        use crate::protocol::{WireCandidate, WireCandidateKind};

        // 1. Backward-compatible JSON deserialization when new rich fields are omitted.
        let legacy_json = r#"{"kind":"candidates","candidates":["家里床","嘉"],"latency_ms":1.1}"#;
        let parsed: IpcResponse = serde_json::from_str(legacy_json).unwrap();
        match parsed {
            IpcResponse::Candidates {
                candidates,
                items,
                segmented_preedit,
                first_char_offset,
                first_syllable_len,
                ..
            } => {
                assert_eq!(candidates, vec!["家里床", "嘉"]);
                assert!(items.is_empty());
                assert_eq!(segmented_preedit, None);
                assert_eq!(first_char_offset, None);
                assert_eq!(first_syllable_len, 0);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        // 2. Segment locking flow: `jialichuang` -> pick `嘉` (3) -> `lichuang` -> pick `立创` (8) -> Commit `嘉立创`.
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        for ch in "jialichuang".chars() {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "家里床".into(), consumed_len: 11, kind: WireCandidateKind::Full },
                WireCandidate { text: "家里创".into(), consumed_len: 11, kind: WireCandidateKind::Full },
                WireCandidate { text: "家里".into(), consumed_len: 5, kind: WireCandidateKind::PrefixWord },
                WireCandidate { text: "家".into(), consumed_len: 3, kind: WireCandidateKind::PrefixChar },
                WireCandidate { text: "嘉".into(), consumed_len: 3, kind: WireCandidateKind::PrefixChar },
            ],
            Some("jia'li'chuang".into()),
            Some(3),
            3,
        );
        assert_eq!(s.panel_preedit(), "jia'li'chuang");
        assert!(!s.is_single_char_mode());

        // Tab enters single-char quick view (index 0 is `家`, index 1 is `嘉`).
        assert_eq!(
            s.handle_key(KeyEvent::Tab, none),
            KeyAction::UpdateComposition { need_convert: false }
        );
        assert!(s.is_single_char_mode());
        assert_eq!(s.current_page().2, &["家".to_owned(), "嘉".to_owned()][..]);

        // Tab again restores original view and selection.
        assert_eq!(
            s.handle_key(KeyEvent::Tab, none),
            KeyAction::UpdateComposition { need_convert: false }
        );
        assert!(!s.is_single_char_mode());
        assert_eq!(s.current_page().2.first().map(String::as_str), Some("家里床"));

        // Enter single-char view and select `嘉` via Digit(2).
        s.handle_key(KeyEvent::Tab, none);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(2), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(s.has_locked());
        assert_eq!(s.locked_text(), "嘉");
        assert_eq!(s.keys(), "lichuang");
        assert_eq!(s.inline_preedit(), "嘉lichuang");
        assert!(!s.is_single_char_mode());

        // Backspace while locked pops `嘉` and restores `jialichuang`.
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(!s.has_locked());
        assert_eq!(s.keys(), "jialichuang");

        // Re-apply candidates and test `[` / `]` bracket pick.
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "嘉利创".into(), consumed_len: 11, kind: WireCandidateKind::Full },
                WireCandidate { text: "家里".into(), consumed_len: 5, kind: WireCandidateKind::PrefixWord },
                WireCandidate { text: "嘉".into(), consumed_len: 3, kind: WireCandidateKind::PrefixChar },
            ],
            Some("jia'li'chuang".into()),
            Some(2),
            3,
        );
        // `[` picks first char `嘉` (3 bytes) and keeps `lichuang`.
        assert_eq!(
            s.handle_key(KeyEvent::RawChar('['), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "嘉");
        assert_eq!(s.keys(), "lichuang");

        // Now complete with `立创`.
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "立创".into(), consumed_len: 8, kind: WireCandidateKind::Full },
                WireCandidate { text: "立".into(), consumed_len: 2, kind: WireCandidateKind::PrefixChar },
            ],
            Some("li'chuang".into()),
            Some(1),
            2,
        );
        assert_eq!(s.panel_preedit(), "嘉 li'chuang");
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "嘉立创".into(),
                learn_keys: Some("jialichuang".into()),
                learn_text: Some("嘉立创".into()),
            }
        );
        assert!(!s.is_composing());

        // 3. `]` picks last char of highlighted word; punctuation while prefix highlighted does not drop trailing keys.
        for ch in "jialichuang".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "家里床".into(), consumed_len: 11, kind: WireCandidateKind::Full },
                WireCandidate { text: "佳丽".into(), consumed_len: 5, kind: WireCandidateKind::PrefixWord },
            ],
            Some("jia'li'chuang".into()),
            None,
            3,
        );
        // Move highlight to prefix `佳丽` (index 1) and press `]` -> locks `丽` (5 bytes), leaves `chuang`.
        s.handle_key(KeyEvent::Down, none);
        assert_eq!(
            s.handle_key(KeyEvent::RawChar(']'), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "丽");
        assert_eq!(s.keys(), "chuang");

        // Pressing comma while a prefix candidate is highlighted promotes the full-span candidate (`创`).
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "创".into(), consumed_len: 6, kind: WireCandidateKind::Full },
                WireCandidate { text: "ch".into(), consumed_len: 2, kind: WireCandidateKind::PrefixChar },
            ],
            Some("chuang".into()),
            Some(1),
            6,
        );
        s.handle_key(KeyEvent::Down, none);
        assert_eq!(
            s.handle_key(KeyEvent::Char(','), none),
            KeyAction::Commit {
                text: "丽创，".into(),
                learn_keys: Some("jialichuang".into()),
                learn_text: Some("丽创".into()),
            }
        );

        // 4. English composing passes `[` through literally instead of triggering first-char pick.
        s.handle_key(KeyEvent::UpperChar('A'), shift);
        assert_eq!(
            s.handle_key(KeyEvent::RawChar('['), none),
            KeyAction::Commit {
                text: "A[".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // 5. 2-syllable `ceshi` with page_size=6: picking #4 `测` (consumed_len=2) locks `测` and keeps `shi`.
        s.set_page_size(6);
        for ch in "ceshi".chars() {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "测试".into(), consumed_len: 5, kind: WireCandidateKind::Full },
                WireCandidate { text: "策士".into(), consumed_len: 5, kind: WireCandidateKind::Full },
                WireCandidate { text: "测时".into(), consumed_len: 5, kind: WireCandidateKind::Full },
                WireCandidate { text: "测".into(), consumed_len: 2, kind: WireCandidateKind::PrefixChar },
                WireCandidate { text: "侧".into(), consumed_len: 2, kind: WireCandidateKind::PrefixChar },
                WireCandidate { text: "策".into(), consumed_len: 2, kind: WireCandidateKind::PrefixChar },
            ],
            Some("ce'shi".into()),
            Some(3),
            2,
        );
        assert_eq!(
            s.handle_key(KeyEvent::Digit(4), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(s.has_locked());
        assert_eq!(s.locked_text(), "测");
        assert_eq!(s.keys(), "shi");
        assert_eq!(s.inline_preedit(), "测shi");
        s.set_rich_candidates(
            vec![
                WireCandidate { text: "试".into(), consumed_len: 3, kind: WireCandidateKind::Full },
                WireCandidate { text: "时".into(), consumed_len: 3, kind: WireCandidateKind::Full },
            ],
            Some("shi".into()),
            Some(0),
            3,
        );
        assert_eq!(
            s.handle_key(KeyEvent::Digit(1), none),
            KeyAction::Commit {
                text: "测试".into(),
                learn_keys: Some("ceshi".into()),
                learn_text: Some("测试".into()),
            }
        );
        assert!(!s.is_composing());
    }

    #[test]
    fn smart_english_punctuation_underscore_and_seamless_identifier_typing() {
        use crate::protocol::{WireCandidate, WireCandidateKind};

        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // 1. `_` defaults to halfwidth `_` even after Chinese text or in idle Chinese mode.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('_'), shift, Some('中')),
            KeyAction::Commit {
                text: "_".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // Disabling `underscore_halfwidth` emits `——` after Chinese, while `smart_english_punct` still protects English/digits.
        s.set_underscore_halfwidth(false);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('_'), shift, Some('中')),
            KeyAction::Commit {
                text: "——".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('_'), shift, Some('a')),
            KeyAction::Commit {
                text: "_".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        s.set_underscore_halfwidth(true);

        // 2. Context-aware `.`: halfwidth at start of line, after digit/alpha/path/space; fullwidth `。` after Hanzi / Chinese closing punct.
        for prev in [None, Some('3'), Some('n'), Some('/'), Some('.'), Some('_'), Some(' ')] {
            assert_eq!(
                s.handle_key_with_context(KeyEvent::Char('.'), none, prev),
                KeyAction::Commit {
                    text: ".".into(),
                    learn_keys: None,
                    learn_text: None,
                },
                "expected '.' after {prev:?}"
            );
        }
        for prev in [Some('好'), Some('）'), Some('”')] {
            assert_eq!(
                s.handle_key_with_context(KeyEvent::Char('.'), none, prev),
                KeyAction::Commit {
                    text: "。".into(),
                    learn_keys: None,
                    learn_text: None,
                },
                "expected '。' after {prev:?}"
            );
        }

        // 3. Context-aware `:`, `^`, `<`, `>`, and `'`: halfwidth after ASCII identifiers/digits, fullwidth after Chinese.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(':'), shift, Some('2')),
            KeyAction::Commit { text: ":".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(':'), shift, Some('说')),
            KeyAction::Commit { text: "：".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('^'), shift, Some('2')),
            KeyAction::Commit { text: "^".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('^'), shift, Some('恩')),
            KeyAction::Commit { text: "……".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('<'), shift, Some('c')),
            KeyAction::Commit { text: "<".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('>'), shift, Some('T')),
            KeyAction::Commit { text: ">".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('<'), shift, Some('读')),
            KeyAction::Commit { text: "《".into(), learn_keys: None, learn_text: None }
        );

        // `don't` emits ASCII `'`; Chinese single quotes open after whitespace, close after text.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('\''), none, Some('n')),
            KeyAction::Commit { text: "'".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('\''), none, Some(' ')),
            KeyAction::Commit { text: "‘".into(), learn_keys: None, learn_text: None }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('\''), none, Some('他')),
            KeyAction::Commit { text: "’".into(), learn_keys: None, learn_text: None }
        );

        // Disabling `smart_english_punct` reverts `.` / `:` / `'` after ASCII back to fullwidth.
        s.set_smart_english_punct(false);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, Some('3')),
            KeyAction::Commit { text: "。".into(), learn_keys: None, learn_text: None }
        );
        s.set_smart_english_punct(true);

        // 4. Fallback tracking when host returns None for context (`GetText` unavailable).
        s.on_focus_change();
        s.note_passthrough_key(KeyEvent::Digit(3), none);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, None),
            KeyAction::Commit { text: ".".into(), learn_keys: None, learn_text: None }
        );
        s.handle_key(KeyEvent::Char('w'), none);
        s.handle_key(KeyEvent::Char('o'), none);
        s.set_candidates(vec!["我".into()]);
        s.handle_key(KeyEvent::Space, none);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, None),
            KeyAction::Commit { text: "。".into(), learn_keys: None, learn_text: None }
        );
        s.note_passthrough_key(KeyEvent::Enter, none);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, None),
            KeyAction::Commit { text: ".".into(), learn_keys: None, learn_text: None }
        );

        // 5. Seamless identifier typing inside uppercase English composing (`Input_Engine`, `README.md`, `Pyn-IME`).
        for (ev, m) in [
            (KeyEvent::UpperChar('I'), shift),
            (KeyEvent::Char('n'), none),
            (KeyEvent::Char('p'), none),
            (KeyEvent::Char('u'), none),
            (KeyEvent::Char('t'), none),
            (KeyEvent::Char('_'), shift),
            (KeyEvent::UpperChar('E'), shift),
            (KeyEvent::Char('n'), none),
            (KeyEvent::Char('g'), none),
            (KeyEvent::Char('i'), none),
            (KeyEvent::Char('n'), none),
            (KeyEvent::Char('e'), none),
        ] {
            assert_eq!(
                s.handle_key(ev, m),
                KeyAction::UpdateComposition { need_convert: false }
            );
        }
        assert_eq!(s.keys(), "Input_Engine");
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "Input_Engine".into(),
                learn_keys: Some("Input_Engine".into()),
                learn_text: Some("Input_Engine".into()),
            }
        );

        for (ev, m) in [
            (KeyEvent::UpperChar('R'), shift),
            (KeyEvent::UpperChar('E'), shift),
            (KeyEvent::UpperChar('A'), shift),
            (KeyEvent::UpperChar('D'), shift),
            (KeyEvent::UpperChar('M'), shift),
            (KeyEvent::UpperChar('E'), shift),
            (KeyEvent::Char('.'), none),
            (KeyEvent::Char('m'), none),
            (KeyEvent::Char('d'), none),
        ] {
            s.handle_key(ev, m);
        }
        assert_eq!(s.keys(), "README.md");
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "README.md".into(),
                learn_keys: Some("README.md".into()),
                learn_text: Some("README.md".into()),
            }
        );

        for (ev, m) in [
            (KeyEvent::UpperChar('P'), shift),
            (KeyEvent::Char('y'), none),
            (KeyEvent::Char('n'), none),
            (KeyEvent::Char('-'), none),
            (KeyEvent::UpperChar('I'), shift),
            (KeyEvent::UpperChar('M'), shift),
            (KeyEvent::UpperChar('E'), shift),
        ] {
            s.handle_key(ev, m);
        }
        assert_eq!(s.keys(), "Pyn-IME");
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "Pyn-IME".into(),
                learn_keys: Some("Pyn-IME".into()),
                learn_text: Some("Pyn-IME".into()),
            }
        );

        // 6. Lowercase Chinese composing + `_` transitions to English (`user_dict`), Backspace reverts to Chinese.
        for ch in "user".chars() {
            assert_eq!(
                s.handle_key(KeyEvent::Char(ch), none),
                KeyAction::UpdateComposition { need_convert: true }
            );
        }
        assert_eq!(
            s.handle_key(KeyEvent::Char('_'), shift),
            KeyAction::UpdateComposition { need_convert: false }
        );
        assert!(s.is_english_composing());
        assert_eq!(s.keys(), "user_");
        // Backspace back to `user` resumes Chinese decoding.
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert!(!s.is_english_composing());
        assert_eq!(
            s.handle_key(KeyEvent::Char('_'), shift),
            KeyAction::UpdateComposition { need_convert: false }
        );
        for ch in "dict".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "user_dict".into(),
                learn_keys: Some("user_dict".into()),
                learn_text: Some("user_dict".into()),
            }
        );

        // 7. Lowercase non-pinyin (`config` with only prefix candidates, no full-span Chinese) + `.` -> `config.json`.
        for ch in "config".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![WireCandidate {
                text: "吃哦".into(),
                consumed_len: 2,
                kind: WireCandidateKind::PrefixWord,
            }],
            Some("c'o'n'f'i'g".into()),
            None,
            1,
        );
        assert_eq!(
            s.handle_key(KeyEvent::Char('.'), none),
            KeyAction::UpdateComposition { need_convert: false }
        );
        for ch in "json".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "config.json".into(),
                learn_keys: Some("config.json".into()),
                learn_text: Some("config.json".into()),
            }
        );

        // Whereas valid full-span pinyin (`nihao` -> `你好`) + `.` still commits `你好。`.
        for ch in "nihao".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![WireCandidate {
                text: "你好".into(),
                consumed_len: 5,
                kind: WireCandidateKind::Full,
            }],
            Some("ni'hao".into()),
            None,
            2,
        );
        assert_eq!(
            s.handle_key(KeyEvent::Char('.'), none),
            KeyAction::Commit {
                text: "你好。".into(),
                learn_keys: Some("nihao".into()),
                learn_text: Some("你好".into()),
            }
        );
    }

    #[test]
    fn long_english_session_learning_undo_and_suggest_protocol() {
        let req = IpcRequest::SuggestEnglish {
            keys: "Antig".into(),
            limit: 15,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let mut cur = Cursor::new(buf);
        let decoded: IpcRequest = read_frame(&mut cur).unwrap();
        assert_eq!(decoded, req);

        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // 1. `take_english_suggest_needed` triggers only when English keys len >= 2 change, not on navigation/paging.
        s.handle_key(KeyEvent::UpperChar('A'), shift);
        assert!(!s.take_english_suggest_needed());
        s.handle_key(KeyEvent::Char('n'), none);
        assert!(s.take_english_suggest_needed());
        assert!(!s.take_english_suggest_needed());
        s.handle_key(KeyEvent::Down, none);
        assert!(!s.take_english_suggest_needed());
        s.handle_key(KeyEvent::PageDown, none);
        assert!(!s.take_english_suggest_needed());

        // 2. Enter commits full long English with `learn_keys`/`learn_text` and arms immediate Backspace undo.
        for ch in "tigravity".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        assert!(s.take_english_suggest_needed());
        assert_eq!(
            s.handle_key(KeyEvent::Enter, none),
            KeyAction::Commit {
                text: "Antigravity".into(),
                learn_keys: Some("Antigravity".into()),
                learn_text: Some("Antigravity".into()),
            }
        );
        assert!(!s.should_consume(KeyEvent::Backspace, none));
        assert!(s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));
        assert!(!s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));

        // 3. Empty-candidate lowercase long English + Space learns and arms undo.
        for ch in "antigravity".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec![]);
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            KeyAction::Commit {
                text: "antigravity".into(),
                learn_keys: Some("antigravity".into()),
                learn_text: Some("antigravity".into()),
            }
        );
        assert!(s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));

        // 4. Punctuation commit separates `learn_text` from trailing punctuation and does NOT arm Backspace undo.
        for (ev, m) in [
            (KeyEvent::UpperChar('T'), shift),
            (KeyEvent::Char('y'), none),
            (KeyEvent::Char('p'), none),
            (KeyEvent::Char('e'), none),
            (KeyEvent::UpperChar('S'), shift),
            (KeyEvent::Char('c'), none),
            (KeyEvent::Char('r'), none),
            (KeyEvent::Char('i'), none),
            (KeyEvent::Char('p'), none),
            (KeyEvent::Char('t'), none),
        ] {
            s.handle_key(ev, m);
        }
        assert_eq!(
            s.handle_key(KeyEvent::Char(','), none),
            KeyAction::Commit {
                text: "TypeScript,".into(),
                learn_keys: Some("TypeScript".into()),
                learn_text: Some("TypeScript".into()),
            }
        );
        assert!(!s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));
    }

    #[test]
    fn forced_chinese_punct_lock_and_idle_brackets() {
        use crate::protocol::{WireCandidate, WireCandidateKind};

        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // 1. Without force lock, idle `[` / `]` emit `【` / `】` after Chinese/start, halfwidth after ASCII ident.
        assert!(s.should_consume(KeyEvent::RawChar('['), none));
        assert!(s.needs_idle_punct_context(KeyEvent::RawChar('['), none));
        assert_eq!(
            s.handle_key_with_context(KeyEvent::RawChar('['), none, None),
            KeyAction::Commit {
                text: "【".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::RawChar(']'), none, Some('好')),
            KeyAction::Commit {
                text: "】".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::RawChar('['), none, Some('r')),
            KeyAction::Commit {
                text: "[".into(),
                learn_keys: None,
                learn_text: None,
            }
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::RawChar(']'), none, Some('0')),
            KeyAction::Commit {
                text: "]".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // 2. Switching to English punct disables idle brackets, then toggle_force_chinese_punct re-enables Chinese punct and locks it.
        assert!(!s.toggle_chinese_punct());
        assert!(!s.should_consume(KeyEvent::RawChar('['), none));
        assert!(s.toggle_force_chinese_punct());
        assert!(s.force_chinese_punct());
        assert!(s.chinese_punct());
        assert!(!s.needs_idle_punct_context(KeyEvent::Char('.'), none));

        // 3. Forced mode bypasses smart_english_punct and underscore_halfwidth for every context.
        for (ev, m, prev, expected) in [
            (KeyEvent::Char('.'), none, None, "。"),
            (KeyEvent::Char('.'), none, Some(' '), "。"),
            (KeyEvent::Char('.'), none, Some('3'), "。"),
            (KeyEvent::Char('.'), none, Some('a'), "。"),
            (KeyEvent::Char('.'), none, Some('好'), "。"),
            (KeyEvent::Char('_'), shift, Some('a'), "——"),
            (KeyEvent::Char('_'), shift, Some('好'), "——"),
            (KeyEvent::Char(':'), shift, Some('2'), "："),
            (KeyEvent::Char('^'), shift, Some('2'), "……"),
            (KeyEvent::Char('<'), shift, Some('c'), "《"),
            (KeyEvent::Char('>'), shift, Some('T'), "》"),
            (KeyEvent::Char('\''), none, Some(' '), "‘"),
            (KeyEvent::Char('\''), none, Some('n'), "’"),
            (KeyEvent::RawChar('['), none, Some('r'), "【"),
            (KeyEvent::RawChar(']'), none, Some('0'), "】"),
        ] {
            assert_eq!(
                s.handle_key_with_context(ev, m, prev),
                KeyAction::Commit {
                    text: expected.into(),
                    learn_keys: None,
                    learn_text: None,
                },
                "expected {expected} for {ev:?} after {prev:?}"
            );
        }

        // 4. Forced mode while composing: lowercase `_` or non-pinyin `.` / uppercase English + punct commit full-width.
        for ch in "users".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_candidates(vec![]);
        assert_eq!(
            s.handle_key(KeyEvent::Char('_'), shift),
            KeyAction::Commit {
                text: "users——".into(),
                learn_keys: Some("users".into()),
                learn_text: Some("users".into()),
            }
        );

        for ch in "config".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![WireCandidate {
                text: "吃哦".into(),
                consumed_len: 2,
                kind: WireCandidateKind::PrefixWord,
            }],
            Some("c'o'n'f'i'g".into()),
            None,
            1,
        );
        assert_eq!(
            s.handle_key(KeyEvent::Char('.'), none),
            KeyAction::Commit {
                text: "config。".into(),
                learn_keys: Some("config".into()),
                learn_text: Some("config".into()),
            }
        );

        s.handle_key(KeyEvent::UpperChar('P'), shift);
        s.handle_key(KeyEvent::Char('y'), none);
        s.handle_key(KeyEvent::Char('n'), none);
        assert_eq!(
            s.handle_key(KeyEvent::Char('.'), none),
            KeyAction::Commit {
                text: "Pyn。".into(),
                learn_keys: None,
                learn_text: None,
            }
        );

        // 5. Composing Chinese `[` / `]` still does first/last-char selection even when forced.
        for ch in "ceshi".chars() {
            s.handle_key(KeyEvent::Char(ch), none);
        }
        s.set_rich_candidates(
            vec![WireCandidate {
                text: "测试".into(),
                consumed_len: 5,
                kind: WireCandidateKind::Full,
            }],
            Some("ce'shi".into()),
            None,
            2,
        );
        assert_eq!(
            s.handle_key(KeyEvent::RawChar('['), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.locked_text(), "测");
        assert_eq!(s.keys(), "shi");
        s.handle_key(KeyEvent::Escape, none);

        // 6. Toggling force off keeps regular Chinese punct; toggling Ctrl+. off clears force lock.
        assert!(!s.toggle_force_chinese_punct());
        assert!(!s.force_chinese_punct());
        assert!(s.chinese_punct());
        assert!(s.toggle_force_chinese_punct());
        assert!(!s.toggle_chinese_punct());
        assert!(!s.chinese_punct());
        assert!(!s.force_chinese_punct());
    }

    fn plain_commit(text: &str) -> KeyAction {
        KeyAction::Commit {
            text: text.into(),
            learn_keys: None,
            learn_text: None,
        }
    }

    fn learned_commit(text: &str, keys: &str, learned: &str) -> KeyAction {
        KeyAction::Commit {
            text: text.into(),
            learn_keys: Some(keys.into()),
            learn_text: Some(learned.into()),
        }
    }

    fn type_keys(s: &mut SessionController, keys: &str) {
        for ch in keys.chars() {
            s.handle_key(KeyEvent::Char(ch), KeyModifiers::default());
        }
    }

    #[test]
    fn context_quotes_and_halfwidth_punct_after_digits() {
        let mut s = SessionController::new();
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // Quotes always need the character before the caret, even when forced; `,` only for
        // smart English punctuation.
        assert!(s.needs_idle_punct_context(KeyEvent::Char('"'), shift));
        assert!(s.needs_idle_punct_context(KeyEvent::Char(','), none));
        s.set_force_chinese_punct(true);
        assert!(s.needs_idle_punct_context(KeyEvent::Char('\''), none));
        assert!(!s.needs_idle_punct_context(KeyEvent::Char(','), none));
        s.set_force_chinese_punct(false);

        // Open at the line start, after whitespace, opening brackets / quotes and `：` / `、`.
        for prev in [
            None,
            Some('\n'),
            Some(' '),
            Some('　'),
            Some('（'),
            Some('《'),
            Some('‘'),
            Some('：'),
            Some('、'),
        ] {
            assert_eq!(
                s.handle_key_with_context(KeyEvent::Char('"'), shift, prev),
                plain_commit("“"),
                "after {prev:?}"
            );
        }
        // Close after text, digits and closing / sentence punctuation.
        for prev in [Some('好'), Some('a'), Some('3'), Some('。'), Some('）'), Some('”')] {
            assert_eq!(
                s.handle_key_with_context(KeyEvent::Char('"'), shift, prev),
                plain_commit("”"),
                "after {prev:?}"
            );
        }
        // `""` types an empty pair; a single quote nests inside a double quote.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('"'), shift, Some('“')),
            plain_commit("”")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('\''), none, Some('“')),
            plain_commit("‘")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('\''), none, Some('字')),
            plain_commit("’")
        );
        // No alternation: the same context always gives the same quote.
        for _ in 0..2 {
            assert_eq!(
                s.handle_key_with_context(KeyEvent::Char('"'), shift, Some(' ')),
                plain_commit("“")
            );
        }

        // A quote typed right after pinyin closes it: `nihao` + `"` -> `你好”`.
        type_keys(&mut s, "nihao");
        s.set_candidates(vec!["你好".into()]);
        assert_eq!(
            s.handle_key(KeyEvent::Char('"'), shift),
            learned_commit("你好”", "nihao", "你好")
        );

        // `,` and `.` after a digit stay halfwidth (`1,000`, `3.14`); after text `,` maps.
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, Some('1')),
            plain_commit(",")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, Some('3')),
            plain_commit(".")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, Some('好')),
            plain_commit("，")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, Some('a')),
            plain_commit("，")
        );
        // Without host context, a digit typed through the IME still counts; a Backspace forgets it.
        s.on_focus_change();
        s.note_passthrough_key(KeyEvent::Digit(1), none);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, None),
            plain_commit(",")
        );
        s.note_passthrough_key(KeyEvent::Digit(1), none);
        assert_eq!(s.handle_key(KeyEvent::Backspace, none), KeyAction::PassThrough);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, None),
            plain_commit("，")
        );
        // Smart English punctuation off, or the forced Chinese lock, keep `，` / `。`.
        s.set_smart_english_punct(false);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, Some('1')),
            plain_commit("，")
        );
        s.set_smart_english_punct(true);
        s.set_force_chinese_punct(true);
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char(','), none, Some('1')),
            plain_commit("，")
        );
        assert_eq!(
            s.handle_key_with_context(KeyEvent::Char('.'), none, Some('1')),
            plain_commit("。")
        );
    }

    #[test]
    fn semicolon_quote_selection_and_comma_period_paging() {
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        let cands = || -> Vec<String> {
            ["是", "时", "事", "市", "使", "世", "室"]
                .into_iter()
                .map(String::from)
                .collect()
        };
        let mut s = SessionController::new();
        assert!(!s.semicolon_quote_select());
        assert!(!s.comma_period_paging());

        // Off (default): `;` / `,` commit the highlighted candidate plus punctuation, `'` separates.
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        assert_eq!(
            s.handle_key(KeyEvent::Char(';'), none),
            learned_commit("是；", "shi", "是")
        );
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        assert_eq!(
            s.handle_key(KeyEvent::Char(','), none),
            learned_commit("是，", "shi", "是")
        );
        type_keys(&mut s, "xian");
        assert_eq!(
            s.handle_key(KeyEvent::Char('\''), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.keys(), "xian'");
        s.handle_key(KeyEvent::Escape, none);

        // On: `;` / `'` pick the 2nd / 3rd candidate of the current page.
        s.set_semicolon_quote_select(true);
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        assert_eq!(
            s.handle_key(KeyEvent::Char(';'), none),
            learned_commit("时", "shi", "时")
        );
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        assert_eq!(
            s.handle_key(KeyEvent::Char('\''), none),
            learned_commit("事", "shi", "事")
        );
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        s.handle_key(KeyEvent::PageDown, none);
        assert_eq!(
            s.handle_key(KeyEvent::Char(';'), none),
            learned_commit("室", "shi", "室")
        );
        // Too few candidates: nothing happens, and `'` no longer separates syllables.
        type_keys(&mut s, "xian");
        s.set_candidates(vec!["先".into()]);
        assert_eq!(s.handle_key(KeyEvent::Char('\''), none), KeyAction::ConsumedNoChange);
        assert_eq!(s.keys(), "xian");
        s.handle_key(KeyEvent::Escape, none);
        // English composing keeps `'` as an apostrophe (`Don't`).
        s.handle_key(KeyEvent::UpperChar('D'), shift);
        type_keys(&mut s, "on");
        assert_eq!(
            s.handle_key(KeyEvent::Char('\''), none),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert_eq!(s.keys(), "Don'");
        s.handle_key(KeyEvent::Escape, none);

        // comma_period_paging: `.` / `,` turn the pages instead of committing.
        s.set_comma_period_paging(true);
        type_keys(&mut s, "shi");
        s.set_candidates(cands());
        let page_turn = KeyAction::UpdateComposition {
            need_convert: false,
        };
        assert_eq!(s.handle_key(KeyEvent::Char('.'), none), page_turn);
        assert_eq!(s.current_page().0, 1);
        assert_eq!(s.handle_key(KeyEvent::Char('.'), none), page_turn);
        assert_eq!(s.current_page().0, 1);
        assert_eq!(s.handle_key(KeyEvent::Char(','), none), page_turn);
        assert_eq!(s.current_page().0, 0);
        assert!(s.is_composing());
        s.handle_key(KeyEvent::Escape, none);
        // Without Chinese candidates `.` still continues an identifier (`config.json`).
        type_keys(&mut s, "config");
        s.set_candidates(vec!["config".into()]);
        assert_eq!(s.handle_key(KeyEvent::Char('.'), none), page_turn);
        assert_eq!(s.keys(), "config.");
        s.handle_key(KeyEvent::Escape, none);

        // Both settings come from the config.
        let mut cfg = crate::config::ImeConfig::default();
        s.apply_config(&cfg, None);
        assert!(!s.semicolon_quote_select() && !s.comma_period_paging());
        cfg.semicolon_quote_select = true;
        cfg.comma_period_paging = true;
        s.apply_config(&cfg, None);
        assert!(s.semicolon_quote_select() && s.comma_period_paging());
    }

    #[test]
    fn v_mode_digits_are_input_and_v_words_still_spell() {
        use crate::protocol::{WireCandidate, WireCandidateKind};
        let none = KeyModifiers::default();
        let mut s = SessionController::new();

        // `v` + digits: digits (also from the keypad) and one `.` are input, not selection keys.
        assert_eq!(
            s.handle_key(KeyEvent::Char('v'), none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        s.set_candidates(vec!["v".into()]);
        for (ev, keys) in [
            (KeyEvent::Digit(3), "v3"),
            (KeyEvent::Char('.'), "v3."),
            (KeyEvent::Digit(1), "v3.1"),
            (KeyEvent::RawChar('4'), "v3.14"),
        ] {
            assert!(s.should_consume(ev, none));
            assert_eq!(
                s.handle_key(ev, none),
                KeyAction::UpdateComposition { need_convert: true }
            );
            assert_eq!(s.keys(), keys);
            assert!(s.is_v_mode());
            assert!(!s.is_english_composing());
        }
        assert_eq!(s.panel_preedit(), "v3.14");
        // A second `.` is ignored.
        assert_eq!(s.handle_key(KeyEvent::Char('.'), none), KeyAction::ConsumedNoChange);
        assert_eq!(s.keys(), "v3.14");
        // Space commits the highlighted server candidate for the whole input (even one that
        // claims a shorter span); the server decides not to learn it.
        s.set_rich_candidates(
            vec![
                WireCandidate {
                    text: "3.14".into(),
                    consumed_len: 5,
                    kind: WireCandidateKind::Full,
                },
                WireCandidate {
                    text: "三点一四".into(),
                    consumed_len: 2,
                    kind: WireCandidateKind::Full,
                },
            ],
            None,
            None,
            0,
        );
        s.handle_key(KeyEvent::Down, none);
        assert_eq!(
            s.handle_key(KeyEvent::Space, none),
            learned_commit("三点一四", "v3.14", "三点一四")
        );
        assert!(!s.is_composing());

        // Enter commits the raw input; `0` is input too.
        s.handle_key(KeyEvent::Char('v'), none);
        s.handle_key(KeyEvent::Digit(1), none);
        s.handle_key(KeyEvent::Digit(0), none);
        assert_eq!(s.keys(), "v10");
        assert_eq!(s.handle_key(KeyEvent::Enter, none), plain_commit("v10"));
        // ... also with the decimal point: `v3.14` + Enter is `v3.14`.
        s.handle_key(KeyEvent::Char('v'), none);
        for ev in [
            KeyEvent::Digit(3),
            KeyEvent::Char('.'),
            KeyEvent::Digit(1),
            KeyEvent::Digit(4),
        ] {
            s.handle_key(ev, none);
        }
        assert_eq!(s.keys(), "v3.14");
        assert_eq!(s.handle_key(KeyEvent::Enter, none), plain_commit("v3.14"));

        // Backspace back to `v` leaves v mode.
        s.handle_key(KeyEvent::Char('v'), none);
        s.handle_key(KeyEvent::Digit(5), none);
        assert_eq!(
            s.handle_key(KeyEvent::Backspace, none),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.keys(), "v");
        assert!(!s.is_v_mode());
        s.handle_key(KeyEvent::Escape, none);

        // Words starting with `v` are unaffected: `very` spells on, and a digit after the
        // ASCII-only `vip` still commits `vip1`.
        type_keys(&mut s, "very");
        assert_eq!(s.keys(), "very");
        assert!(!s.is_v_mode());
        s.handle_key(KeyEvent::Escape, none);
        type_keys(&mut s, "vip");
        s.set_candidates(vec!["vip".into()]);
        assert_eq!(s.handle_key(KeyEvent::Digit(1), none), plain_commit("vip1"));
        // `.` right after `v` (no digits yet) is no v mode: `v.s.` stays an English
        // abbreviation.
        type_keys(&mut s, "v");
        s.set_candidates(vec!["v".into()]);
        s.handle_key(KeyEvent::Char('.'), none);
        type_keys(&mut s, "s");
        s.handle_key(KeyEvent::Char('.'), none);
        assert_eq!(s.keys(), "v.s.");
        assert!(!s.is_v_mode());
        assert!(s.is_english_composing());
    }

    #[test]
    fn screen_fitted_pages_limit_selection_and_paging() {
        let none = KeyModifiers::default();
        let mut s = SessionController::new();
        let cands: Vec<String> = ["是", "时", "事", "市", "使", "世", "室", "式"]
            .into_iter()
            .map(String::from)
            .collect();
        type_keys(&mut s, "shi");
        s.set_candidates(cands.clone());
        // The UI fits 3 + 4 + 1 candidates on its pages.
        s.set_page_starts(Some(vec![0, 3, 7]));
        assert_eq!(s.current_page(), (0, 3, &cands[0..3], 0));
        // A digit beyond what the page shows does nothing.
        assert_eq!(s.handle_key(KeyEvent::Digit(4), none), KeyAction::ConsumedNoChange);
        // Paging follows the fitted pages.
        s.handle_key(KeyEvent::PageDown, none);
        assert_eq!(s.current_page(), (1, 3, &cands[3..7], 0));
        s.handle_key(KeyEvent::PageDown, none);
        assert_eq!(s.current_page(), (2, 3, &cands[7..8], 0));
        s.handle_key(KeyEvent::PageUp, none);
        assert_eq!(s.current_page().0, 1);
        // Arrow keys cross page boundaries.
        s.handle_key(KeyEvent::Left, none);
        assert_eq!(s.current_page(), (0, 3, &cands[0..3], 2));
        // Digit 4 on the second page picks its 4th item.
        s.handle_key(KeyEvent::PageDown, none);
        assert_eq!(
            s.handle_key(KeyEvent::Digit(4), none),
            learned_commit("室", "shi", "室")
        );

        // Invalid layouts are ignored; new candidates reset to fixed pages.
        type_keys(&mut s, "shi");
        s.set_candidates(cands.clone());
        s.set_page_starts(Some(vec![0, 6]));
        assert_eq!(s.current_page().2.len(), 5);
        s.set_page_starts(Some(vec![1, 3]));
        assert_eq!(s.current_page().2.len(), 5);
        s.set_page_starts(Some(vec![0, 2, 5]));
        assert_eq!(s.current_page().2.len(), 2);
        s.set_candidates(cands.clone());
        assert_eq!(s.current_page().2.len(), 5);

        // Mouse picks go through the digit path and only reach shown candidates.
        s.set_page_starts(Some(vec![0, 2, 5]));
        assert_eq!(s.pick_on_page(2), KeyAction::ConsumedNoChange);
        assert_eq!(s.highlighted_candidate().as_deref(), Some("是"));
        assert_eq!(s.pick_on_page(1), learned_commit("时", "shi", "时"));
        assert_eq!(s.pick_on_page(0), KeyAction::ConsumedNoChange);
    }

    #[test]
    fn shift_tap_side_hold_limit_and_mouse_cancel() {
        use crate::config::ShiftToggleKey;
        use crate::session::ShiftSide;
        use std::time::Duration;

        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        let tap = |s: &mut SessionController, side: Option<ShiftSide>| {
            s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
            if let Some(side) = side {
                s.note_shift_side(side);
            }
            s.take_preserved_shift_tap()
        };
        let mut s = SessionController::new();

        // Default: either Shift toggles.
        assert_eq!(tap(&mut s, Some(ShiftSide::Right)), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(tap(&mut s, Some(ShiftSide::Left)), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::Chinese);

        // Left only: the right Shift, and presses whose side is unknown, do nothing.
        s.set_shift_toggle_key(ShiftToggleKey::Left);
        assert_eq!(tap(&mut s, Some(ShiftSide::Right)), None);
        assert_eq!(tap(&mut s, None), None);
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(tap(&mut s, Some(ShiftSide::Left)), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        // The key-up path checks the side too.
        s.set_shift_toggle_key(ShiftToggleKey::Right);
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        s.note_shift_side(ShiftSide::Left);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::PassThrough);
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        s.note_shift_side(ShiftSide::Right);
        assert_eq!(s.handle_key(KeyEvent::ShiftUp, none), KeyAction::ConsumedNoChange);
        assert_eq!(s.mode(), InputMode::Chinese);
        s.set_shift_toggle_key(ShiftToggleKey::Both);

        // A mouse click while Shift is held (Shift+click selection) cancels the tap.
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        s.cancel_shift_tap();
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert_eq!(s.mode(), InputMode::Chinese);
        // ... and the next clean tap works again.
        assert_eq!(tap(&mut s, None), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        assert_eq!(tap(&mut s, None), Some(KeyAction::ConsumedNoChange));

        // Holding Shift longer than the limit is not a tap; a quick tap still is.
        s.set_shift_tap_max_hold(Some(Duration::from_millis(200)));
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(s.take_preserved_shift_tap(), None);
        assert_eq!(s.mode(), InputMode::Chinese);
        assert_eq!(tap(&mut s, None), Some(KeyAction::ConsumedNoChange));
        assert_eq!(s.mode(), InputMode::English);
        // A dropped key-up (recovered on the next key) cannot be timed and still toggles.
        s.note_test_key_with_repeat(KeyEvent::ShiftDown, shift, false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            s.consume_dropped_shift_tap(KeyEvent::Char('a'), none),
            Some(KeyAction::ConsumedNoChange)
        );
        assert_eq!(s.mode(), InputMode::Chinese);
    }

    #[test]
    fn undo_flag_highlight_and_refresh_helpers() {
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        let mut s = SessionController::new();
        type_keys(&mut s, "wo");
        s.set_candidates(vec!["我".into(), "窝".into()]);
        assert_eq!(s.highlighted_candidate().as_deref(), Some("我"));
        s.handle_key(KeyEvent::Right, none);
        assert_eq!(s.highlighted_candidate().as_deref(), Some("窝"));
        // Refresh after forgetting a word re-decodes Chinese ...
        assert_eq!(
            s.refresh_action(),
            KeyAction::UpdateComposition { need_convert: true }
        );
        assert_eq!(s.handle_key(KeyEvent::Space, none), learned_commit("窝", "wo", "窝"));
        assert_eq!(s.refresh_action(), KeyAction::ConsumedNoChange);
        // A commit arms the Backspace undo until something clears it.
        assert!(s.undo_armed());
        s.clear_pending_undo();
        assert!(!s.undo_armed());
        assert!(!s.should_undo_on_passthrough_key(KeyEvent::Backspace, none));
        // ... and re-suggests English words.
        s.handle_key(KeyEvent::UpperChar('H'), shift);
        type_keys(&mut s, "el");
        let _ = s.take_english_suggest_needed();
        assert_eq!(
            s.refresh_action(),
            KeyAction::UpdateComposition {
                need_convert: false
            }
        );
        assert!(s.take_english_suggest_needed());
    }
}
