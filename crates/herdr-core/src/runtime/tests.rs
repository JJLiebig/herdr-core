use super::*;
use serde_json::{Value, json};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

#[tokio::test(start_paused = true)]
async fn expiring_an_ended_terminals_image_wait_does_not_recreate_its_gate() {
    let (core, root) = test_core();
    core.lock().image_deadlines.insert(1, (1, tokio::time::Instant::now()));
    let timer = tokio::spawn(core.clone().expire_image_answers());
    tokio::task::yield_now().await;
    assert!(core.lock().image_deadlines.is_empty());
    let gate_recreated = core.lock().gates.contains_key(&1);
    timer.abort();
    let _ = timer.await;
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
    assert!(!gate_recreated);
}

#[tokio::test(start_paused = true)]
async fn image_streams_share_one_timer_task_and_keep_the_latest_deadline() {
    use crate::viewers::{AttachRequest, Display};
    let (core, root) = test_core();
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, Screen::new(80, 24, 1 << 20));
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        id
    };
    let viewer = Arc::new(crate::wire::Conn::default());
    let channel = core
        .attach(
            &viewer,
            id,
            AttachRequest {
                observe: false,
                resize_notifications: false,
                size_control: false,
                history: 0,
                size: (80, 24),
                display: Display::default(),
                resumed: false,
            },
        )
        .unwrap();
    while frames.try_recv().is_ok() {}
    let runtime = tokio::runtime::Handle::current();
    let baseline = runtime.metrics().num_alive_tasks();
    let timer = tokio::spawn(core.clone().expire_image_answers());
    let probe = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c";
    for _ in 0..1000 {
        core.output(&mut core.lock(), id, "fake", probe);
        core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c"));
        assert!(frames.try_recv().is_err());
        assert_eq!(core.lock().image_deadlines.len(), 1);
        assert_eq!(runtime.metrics().num_alive_tasks(), baseline + 1);
    }
    // An old, answered wait cannot release a newer unanswered one.
    let wait = crate::relay::image_answer_wait();
    tokio::time::advance(wait / 2).await;
    core.output(&mut core.lock(), id, "fake", probe);
    tokio::task::yield_now().await;
    tokio::time::advance(wait / 2 + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert!(frames.try_recv().is_err());
    tokio::time::advance(wait / 2).await;
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[?62;22c"));
    assert!(core.lock().image_deadlines.is_empty());
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b_Gi=31;OK\x1b\\"));
    // A complete answer received while input is gated owns its following DA1.
    for expire_before_release in [false, true] {
        core.lock().gates.entry(id).or_default().set_busy(true);
        core.output(&mut core.lock(), id, "fake", probe);
        core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
        assert!(frames.try_recv().is_err());
        if expire_before_release {
            tokio::time::advance(wait * 2).await;
            tokio::task::yield_now().await;
            assert!(frames.try_recv().is_err(), "expiry cannot overtake a queued answer");
        }
        let held = core.lock().gates.get_mut(&id).unwrap().set_busy(false);
        assert_eq!(held, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c");
    }
    // The program can write DA1 in a later output chunk, after its answer was queued.
    core.lock().gates.entry(id).or_default().set_busy(true);
    core.output(&mut core.lock(), id, "fake", b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
    core.output(&mut core.lock(), id, "fake", b"\x1b[c\x1b[6n\x1b[5n");
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[1;1R\x1b[0n"));
    assert!(frames.try_recv().is_err(), "later DA1 cannot overtake a queued answer");
    let held = core.lock().gates.get_mut(&id).unwrap().set_busy(false);
    assert_eq!(held, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c");
    core.lock().gates.entry(id).or_default().set_busy(true);
    core.output(&mut core.lock(), id, "fake", probe);
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
    core.output(&mut core.lock(), id, "fake", b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
    tokio::time::advance(wait * 2).await;
    tokio::task::yield_now().await;
    assert!(frames.try_recv().is_err(), "a later expiry cannot overtake an earlier queued answer");
    let held = core.lock().gates.get_mut(&id).unwrap().set_busy(false);
    assert_eq!(held, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c\x1b[?62;22c");
    core.output(&mut core.lock(), id, "fake", probe);
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=99;O", true);
    assert_eq!(
        frames.try_recv().unwrap(),
        proto::frame(proto::INPUT, id, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c\x1b_Gi=99;O")
    );
    core.viewer_input(&viewer, channel, b"K\x1b\\", true);
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"K\x1b\\"));
    core.lock().gates.entry(id).or_default().set_busy(true);
    core.output(&mut core.lock(), id, "fake", probe);
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
    core.output(&mut core.lock(), id, "fake", b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
    core.detach(&viewer, Some(channel));
    while let Ok(frame) = frames.try_recv() {
        assert_ne!(frame[0], proto::INPUT, "detaching cannot bypass an earlier queued answer");
    }
    let held = core.lock().gates.get_mut(&id).unwrap().set_busy(false);
    assert_eq!(held, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c\x1b[?62;22c");
    timer.abort();
    let _ = timer.await;
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn handover_carries_held_replies_and_answers_including_final_holder_output() {
    use crate::viewers::{AttachRequest, Display};
    let (core, root) = test_core();
    let (writer, frames) = mpsc::channel();
    let (bye, done) = mpsc::channel();
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, Screen::new(80, 24, 1 << 20));
        st.holders.push(Link {
            writer,
            pid: 0,
            instance: "fake".into(),
            current: true,
            bye: bye.clone(),
            bye_rx: Some(done),
        });
        id
    };
    let viewer = Arc::new(crate::wire::Conn::default());
    let channel = core
        .attach(
            &viewer,
            id,
            AttachRequest {
                observe: false,
                resize_notifications: false,
                size_control: false,
                history: 0,
                size: (80, 24),
                display: Display::default(),
                resumed: false,
            },
        )
        .unwrap();
    while frames.try_recv().is_ok() {}
    core.lock().gates.entry(id).or_default().set_busy(true);
    core.output(&mut core.lock(), id, "fake", b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
    core.viewer_input(&viewer, channel, b"\x1b_Gi=31;OK\x1b\\", true);
    assert!(frames.try_recv().is_err());
    let last_output = core.clone();
    let holder = std::thread::spawn(move || {
        let goodbye = frames.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(goodbye[0], proto::GOODBYE);
        last_output.output(&mut last_output.lock(), id, "fake", b"\x1b_Gi=32,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
        bye.send(()).unwrap();
    });
    core.handover().await.unwrap();
    holder.join().unwrap();
    let successor = core;
    {
        let mut st = successor.lock();
        st.reg = read_state(&successor.paths.state.join("terminals.json")).unwrap();
        st.gates.clear();
        st.relays.clear();
        st.screens.clear();
    }
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    {
        let mut st = successor.lock();
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "fake".into(),
            pid: 0,
            build: crate::client::build_id(),
            login_session: None,
            draining: false,
            previous: "handover".into(),
            terminals: vec![proto::HeldTerminal {
                id,
                pid: 0,
                cols: 80,
                rows: 24,
                exit: None,
                raw_offset: 0,
                saved_offset: 0,
            }],
        };
        successor.adopt(&mut st, &welcome, HashMap::new());
        assert!(st.reg.replies.is_empty());
        assert!(st.reg.drafts.is_empty());
    }
    assert_eq!(
        frames.try_recv().unwrap(),
        proto::frame(proto::INPUT, id, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c\x1b[?62;22c")
    );
    assert!(frames.try_recv().is_err(), "carried replies are delivered once");
    drop(successor);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn keys_pressed_during_a_paste_follow_its_submit() {
    use crate::viewers::{AttachRequest, Display};
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    let (core, root) = test_core();
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, Screen::new(80, 24, 1 << 20));
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        id
    };
    let person = Arc::new(crate::wire::Conn::default());
    let channel = core
        .attach(
            &person,
            id,
            AttachRequest {
                observe: false,
                resize_notifications: false,
                size_control: false,
                history: 0,
                size: (80, 24),
                display: Display::default(),
                resumed: false,
            },
        )
        .unwrap();
    // Ignore attach's resize frames. From here the fake holder sees only input.
    while frames.try_recv().is_ok() {}
    {
        let sending = core.send(id, "abc", false, None, false, true);
        tokio::pin!(sending);
        poll_fn(|cx| {
            assert!(sending.as_mut().poll(cx).is_pending(), "the paste must pause before submit");
            Poll::Ready(())
        })
        .await;
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"abc"));
        assert!(frames.try_recv().is_err());
        core.viewer_input(&person, channel, b"Z", false);
        assert!(frames.try_recv().is_err(), "the person's keys must stay held");
        tokio::time::advance(crate::input::PASTE_GAP).await;
        sending.await.unwrap();
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\r"));
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"Z"));
    }
    drop(core);
    remove_root(&root);
}

fn input_target(core: &Core) -> (u32, mpsc::Receiver<Vec<u8>>) {
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, Screen::new(80, 24, 1 << 20));
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        id
    };
    (id, frames)
}

#[tokio::test(start_paused = true)]
async fn send_if_done_checks_again_after_a_draft() {
    let (core, root) = test_core();
    let (id, frames) = input_target(&core);
    core.output(&mut core.lock(), id, "fake", b"\x1b]7501;state=done\x07");
    assert_eq!(core.lock().reg.terminals[&id].status.as_ref().unwrap().state, "done");
    core.lock().gates.entry(id).or_default().viewer(b"draft", true);
    {
        let call = crate::api::Call { core: &core, conn: None, plain: None };
        let params = json!({"terminal": crate::terminals::address(id), "if": "done", "text": "reply"});
        let mut send = pin!(crate::api::dispatch(&call, "terminal.send", params));
        assert!(send.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        core.output(&mut core.lock(), id, "fake", b"\x1b]7501;state=clear\x07");
        core.lock().gates.get_mut(&id).unwrap().viewer(b"\x15", true);
        assert_eq!(send.await.unwrap_err().kind, "status_mismatch");
        assert!(frames.try_recv().is_err(), "nothing should reach the shell");
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_no_submit_send_pastes_without_pressing_a_submit_key() {
    let (core, root) = test_core();
    let (id, frames) = input_target(&core);
    // The draft comes from a child that owes this terminal a report.
    let kid = {
        let mut st = core.lock();
        let parent = Some(crate::terminals::address(id));
        let kid =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], parent, ..Default::default() }, 0);
        let kid = kid.unwrap();
        st.reg.terminals.get_mut(&kid).unwrap().asked = Some(0);
        kid
    };
    let call = crate::api::Call { core: &core, conn: None, plain: None };
    let params = json!({"terminal": crate::terminals::address(id), "text": "draft\n\r\n", "no_submit": true,
        "caller": crate::terminals::address(kid)});
    let mut waiting = params.clone();
    waiting["wait"] = true.into();
    let refused = crate::api::dispatch(&call, "terminal.send", waiting).await.unwrap_err();
    assert_eq!(refused.kind, "invalid_params");
    assert!(frames.try_recv().is_err(), "a refused send types nothing");

    let sent = crate::api::dispatch(&call, "terminal.send", params).await.unwrap();
    assert!(sent["started"].is_null(), "{sent}");
    // Unbracketed, a trailing line break would be Enter: it is dropped.
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"draft"));
    assert!(frames.try_recv().is_err(), "no submit key follows the paste");
    {
        let st = core.lock();
        let kid = &st.reg.terminals[&kid];
        assert_eq!((kid.asked, kid.told_parent), (Some(0), false), "a draft is not the child's report");
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn server_exit_flushes_even_when_background_tasks_still_own_core() {
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (release, blocked) = mpsc::channel();
    Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(())
    })
    .unwrap();
    let background_owner = core.clone();
    core.save(&core.lock());
    let finish = crate::server::finish(&core);
    tokio::pin!(finish);
    let waited = tokio::time::timeout(Duration::from_millis(10), &mut finish).await.is_err();
    release.send(()).unwrap();
    if waited {
        finish.await.unwrap();
    }
    drop(background_owner);
    remove_root(&root);
    assert!(waited, "serve returned before its queued snapshot finished");
}

#[tokio::test]
async fn server_stop_succeeds_even_when_the_registry_flush_times_out() {
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (release, blocked) = mpsc::channel();
    let mut first = true;
    Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        if first {
            first = false;
            blocked.recv_timeout(Duration::from_secs(15)).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None };
    let started = Instant::now();
    let stop = crate::api::dispatch(&call, "server.stop", json!({})).await;
    release.send(()).unwrap();
    core.flush_saved().await.unwrap();
    drop(core);
    remove_root(&root);
    assert!(started.elapsed() >= Duration::from_secs(10), "stuck disks must still time out");
    assert_eq!(stop.unwrap()["stopped"], true);
}

#[tokio::test]
async fn a_wait_leaves_nothing_registered_however_it_ends() {
    let (core, root) = test_core();
    let spec = || crate::wait::WaitSpec { output: Some("never".into()), timeout: Duration::ZERO, after_turn: None };
    let new = || crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
    let (done, quiet) = {
        let mut st = core.lock();
        let done = st.reg.create(new(), now_ms()).unwrap();
        st.reg.finish(done, Some(0), None, "exited", now_ms());
        (done, st.reg.create(new(), now_ms()).unwrap())
    };
    // Neither sends anything afterwards that would clear a stale registration.
    assert_eq!(core.wait(done, spec(), None).await.reason, "exit");
    assert_eq!(core.wait(quiet, spec(), None).await.reason, "timeout");
    let left = {
        let st = core.lock();
        (st.events.subs.len(), st.output_watch.values().map(Vec::len).sum::<usize>())
    };
    drop(core);
    remove_root(&root);
    assert_eq!(left, (0, 0), "(event subscriptions, output watchers) left behind");
}

fn test_core() -> (Arc<Core>, PathBuf) {
    let root = std::env::temp_dir().join(format!("hc-persistence-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    (core, root)
}

fn block_registry_writer(core: &mut Arc<Core>) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let path = core.paths.state.join("terminals.json");
    let (started, writes) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    Arc::get_mut(core).unwrap().registry_writer = RegistryWriter::start(move |bytes| {
        let _ = started.send(());
        let _ = blocked.recv();
        write_atomic(&path, bytes)
    })
    .unwrap();
    (release, writes)
}

#[tokio::test]
async fn terminal_reads_skip_unrelated_registry_writes() {
    use crate::terminals::{NewTerminal, address};

    let (mut core, root) = test_core();
    let (release, writes) = block_registry_writer(&mut core);
    let (parent, child) = {
        let mut st = core.lock();
        let parent = st.reg.create(NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms()).unwrap();
        let child = st
            .reg
            .create(
                NewTerminal { argv: vec!["sh".into()], parent: Some(address(parent)), ..Default::default() },
                now_ms(),
            )
            .unwrap();
        st.reg.finish(child, Some(0), None, "exited", now_ms());
        core.news(&mut st, child);
        core.save(&st);
        (parent, child)
    };
    writes.recv().unwrap();
    {
        let call = crate::api::Call { core: &core, conn: None, plain: None };
        let mut cx = Context::from_waker(Waker::noop());
        let get = json!({"terminal": address(child)});
        let list = pin!(crate::api::dispatch(&call, "terminal.list", json!({"all": true}))).poll(&mut cx);
        let lookup = pin!(crate::api::dispatch(&call, "terminal.get", get.clone())).poll(&mut cx);
        let (Poll::Ready(Ok(list)), Poll::Ready(Ok(lookup))) = (&list, &lookup) else {
            panic!("reads must answer with the writer blocked: list={list:?}, get={lookup:?}");
        };
        assert!(list["terminals"].as_array().unwrap().iter().any(|t| t["address"] == address(child)));
        assert_eq!(lookup["address"], address(child));

        let mut from_parent = get;
        from_parent["caller"] = address(parent).into();
        let mut acknowledge = pin!(crate::api::dispatch(&call, "terminal.get", from_parent.clone()));
        assert!(acknowledge.as_mut().poll(&mut cx).is_pending());
        release.send(()).unwrap();
        writes.recv().unwrap();
        assert!(acknowledge.as_mut().poll(&mut cx).is_pending(), "the acknowledgement must reach disk");
        assert!(matches!(
            pin!(crate::api::dispatch(&call, "terminal.get", from_parent)).poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
        release.send(()).unwrap();
        assert_eq!(acknowledge.await.unwrap()["address"], address(child));
    }
    let saved: Registry = read_state(&core.paths.state.join("terminals.json")).unwrap();
    assert_eq!(saved.terminals[&child].seen, 1);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(start_paused = true)]
async fn terminal_reads_wait_for_pruning_and_skip_later_writes() {
    use crate::terminals::NewTerminal;

    let (mut core, root) = test_core();
    let (release, writes) = block_registry_writer(&mut core);
    let new = || NewTerminal { argv: vec!["sh".into()], ..Default::default() };
    let expired = {
        let mut st = core.lock();
        let expired = st.reg.create(new(), 0).unwrap();
        st.reg.finish(expired, Some(0), None, "exited", 0);
        st.machines.push(
            serde_json::from_value(
                json!({"name": "away", "target": "away", "id": "away", "host": "away", "version": "test"}),
            )
            .unwrap(),
        );
        st.lines.insert("away".into(), crate::remote::LineState::Connecting);
        core.save(&st);
        expired
    };
    writes.recv().unwrap();
    let reply = {
        let call = crate::api::Call { core: &core, conn: None, plain: None };
        let mut list = pin!(crate::api::dispatch(&call, "terminal.list", json!({"all": true})));
        assert!(list.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(!core.lock().reg.terminals.contains_key(&expired));
        release.send(()).unwrap();
        writes.recv().unwrap();

        // Queue another save before the remote list lookup can finish.
        {
            let mut st = core.lock();
            st.reg.create(new(), now_ms()).unwrap();
            core.save(&st);
            st.lines.remove("away");
        }
        core.changed.notify_waiters();
        assert!(tokio::time::timeout(Duration::from_secs(1), &mut list).await.is_err(), "pruning must reach disk");

        release.send(()).unwrap();
        writes.recv().unwrap();
        let reply = list.await;
        let saved: Registry = read_state(&core.paths.state.join("terminals.json")).unwrap();
        assert!(saved.terminals.is_empty(), "the prune reached disk and the later save is still blocked");
        reply
    };
    release.send(()).unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(reply.expect("list must skip the later save")["terminals"], json!([]));
}

#[tokio::test]
async fn kept_recovery_waits_for_its_own_normal_sweep() {
    let (core, root) = test_core();
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    let [ready, waiting] = {
        let mut st = core.lock();
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        ["ready", "sweeping"].map(|scope| {
            let id = st
                .reg
                .create(crate::terminals::NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0)
                .unwrap();
            st.reg.terminals.get_mut(&id).unwrap().scope = Some(scope.into());
            st.reg.finish(id, None, Some(signal::TERM), "signaled", 0);
            id
        })
    };

    // Represent a normal-end sweep that has started and has yet to finish.
    core.normal_sweeps.lock().unwrap().insert("sweeping".into());
    core.clone().recover_kept(true).await;
    let before_cleanup: Vec<_> = frames.try_iter().collect();
    core.normal_sweeps.lock().unwrap().remove("sweeping");
    core.clone().recover_kept(true).await;
    let after_cleanup: Vec<_> = frames.try_iter().collect();
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();

    let spawn_ids = |frames: Vec<Vec<u8>>| {
        frames
            .iter()
            .map(|frame| {
                let (kind, id, _) = proto::read(&mut frame.as_slice()).unwrap().unwrap();
                assert_eq!(kind, proto::SPAWN);
                id
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(spawn_ids(before_cleanup), [ready]);
    assert_eq!(spawn_ids(after_cleanup), [waiting]);
}

#[tokio::test]
async fn label_and_kill_reply_with_the_record_observed_before_flushing() {
    for method in ["terminal.kill", "terminal.label"] {
        let (mut core, root) = test_core();
        core.flush_saved().await.unwrap();
        let (release, blocked) = mpsc::channel();
        Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
        let id = {
            let mut st = core.lock();
            let id = st
                .reg
                .create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms())
                .unwrap();
            st.reg.finish(id, Some(0), None, "exited", now_ms());
            core.save(&st);
            id
        };
        let reply = {
            let call = crate::api::Call { core: &core, conn: None, plain: None };
            let request =
                crate::api::dispatch(&call, method, json!({"terminal": crate::terminals::address(id), "labels": {}}));
            tokio::pin!(request);
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut request).await.is_err());
            core.lock().reg.terminals.get_mut(&id).unwrap().turn = 1;
            // Label queued a second snapshot; kill reused the existing one.
            release.send(()).unwrap();
            let _ = release.send(());
            request.await.unwrap()
        };
        let captured = reply["turn"].clone();
        drop(core);
        remove_root(&root);
        assert_eq!(captured, 0, "{method} returned a turn observed after its barrier: {reply}");
    }
}

#[cfg(unix)]
#[test]
fn a_blocked_registry_write_does_not_hold_the_core_lock() {
    use std::os::unix::ffi::OsStrExt;
    let root = crate::test_tmp().join(format!("hc-save-lock-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !core.paths.state.join("terminals.json").exists() {
        assert!(Instant::now() < deadline, "startup registry was not written");
        std::thread::sleep(Duration::from_millis(1));
    }
    let tmp = core.paths.state.join("terminals.tmp");
    let name = std::ffi::CString::new(tmp.as_os_str().as_bytes()).unwrap();
    // Opening this temporary file for writing waits for a reader, like a stalled disk.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (saved, done) = mpsc::channel();
    let saving = core.clone();
    let worker = std::thread::spawn(move || {
        saving.save(&saving.lock());
        saved.send(()).unwrap();
    });
    let returned = done.recv_timeout(Duration::from_millis(250)).is_ok();
    let unlocked = core.state.try_lock().is_ok();
    // Always release the blocked write, even when checking the old synchronous implementation.
    let reader = std::fs::File::open(&tmp).unwrap();
    worker.join().unwrap();
    drop(core);
    drop(reader);
    remove_root(&root);
    assert!(returned && unlocked, "saving to a stalled disk must leave output and input free to take the core lock");
}

#[tokio::test]
async fn a_prepared_restart_survives_sigterm_and_rejects_stop() {
    let root = std::env::temp_dir().join(format!("hc-restart-stop-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None };
    crate::api::dispatch(&call, "server.restart", serde_json::json!({})).await.unwrap();
    crate::restart::on_sigterm(&core);
    assert!(core.paths.state.join("restart-env.json").exists(), "SIGTERM keeps the explicit restart's note");
    let error = crate::api::dispatch(&call, "server.stop", serde_json::json!({})).await.unwrap_err();
    assert_eq!(error.kind, "unavailable");
    assert!(!core.lock().stopping, "a prepared handoff keeps its holders");
    crate::restart::discard(&core.paths);
    core.restart.store(false, std::sync::atomic::Ordering::SeqCst);
    crate::api::dispatch(&call, "server.stop", serde_json::json!({})).await.unwrap();
    assert!(crate::restart::prepare(&core, None).is_err(), "a stop already in progress wins");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn host_shutdown_is_lost_without_overriding_explicit_actions() {
    for (killed, stopping, shutdown, expected) in [
        (false, false, false, "exited"),
        (false, false, true, "host_shutdown"),
        (false, true, false, "server_stop"),
        (false, true, true, "server_stop"),
        (true, false, false, "killed"),
        (true, false, true, "killed"),
        (true, true, false, "killed"),
        (true, true, true, "killed"),
    ] {
        assert_eq!(finish_reason(killed, stopping, shutdown), expected);
    }
}

#[cfg(unix)]
#[test]
fn a_new_holder_of_another_build_reports_both_identities() {
    let root = crate::test_tmp().join(format!("hc-holder-build-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let (stream, mut holder) = UnixStream::pair().unwrap();
    let fake = std::thread::spawn(move || {
        assert_eq!(proto::read(&mut holder).unwrap().unwrap().0, proto::HELLO);
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "other".into(),
            pid: 0,
            build: "other-build".into(),
            login_session: None,
            draining: false,
            previous: "none".into(),
            terminals: vec![],
        };
        io::Write::write_all(&mut holder, &proto::json_frame(proto::WELCOME, 0, &welcome)).unwrap();
        assert_eq!(proto::read(&mut holder).unwrap().unwrap().0, proto::DRAIN);
    });
    let err = core.take_over(stream, true, &root.join("run/core.holder.x.sock"), None).unwrap_err().to_string();
    assert!(err.contains("other-build"), "{err}");
    assert!(err.contains(&crate::client::build_id()), "{err}");
    assert!(core.lock().holders.is_empty());
    fake.join().unwrap();
    drop(core);
    remove_root(&root);
}

/// A frame no core can read: the reader of a link that gets it fails.
#[cfg(unix)]
const GARBAGE: [u8; 9] = [proto::OUTPUT, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff];

/// A core with one live terminal on a fake holder. Each connection's hello is
/// answered as told ("welcome", "garbage", or both), and the fake reports
/// what it saw: connection number, then "hello", "no hello" or "closed".
#[cfg(unix)]
fn on_fake_holder(root: &std::path::Path, answers: &[&str]) -> (Arc<Core>, u32, mpsc::Receiver<String>) {
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let id = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        id
    };
    let held = proto::HeldTerminal { id, pid: 0, cols: 80, rows: 24, exit: None, raw_offset: 0, saved_offset: 0 };
    let welcome = proto::Welcome {
        version: proto::VERSION,
        instance: "fake".into(),
        pid: 0,
        build: crate::client::build_id(),
        login_session: None,
        draining: false,
        previous: "crash".into(),
        terminals: vec![held],
    };
    let mut welcome = proto::json_frame(proto::WELCOME, 0, &welcome);
    welcome.extend(proto::frame(proto::TAIL, id, b""));
    let socket = root.join("run/core.holder.fake.sock");
    let listener = platform::listen(&socket).unwrap();
    let answers: Vec<Vec<u8>> = answers
        .iter()
        .map(|a| {
            let mut frames = if a.contains("welcome") { welcome.clone() } else { vec![] };
            if a.contains("garbage") {
                frames.extend(GARBAGE);
            }
            frames
        })
        .collect();
    let (heard, reports) = mpsc::channel();
    std::thread::spawn(move || {
        for (n, (stream, answer)) in listener.incoming().zip(answers).enumerate() {
            let (mut stream, heard) = (stream.unwrap(), heard.clone());
            std::thread::spawn(move || {
                let Ok(Some(_)) = proto::read(&mut stream) else {
                    return heard.send(format!("{n} no hello")).unwrap();
                };
                heard.send(format!("{n} hello")).unwrap();
                std::thread::sleep(Duration::from_millis(50)); // time for the test to act, well within RELINK_WAIT
                let _ = io::Write::write_all(&mut stream, &answer);
                while let Ok(Some(_)) = proto::read(&mut stream) {} // the core's frames, until it closes
                let _ = heard.send(format!("{n} closed"));
            });
        }
    });
    core.take_over(platform::connect(&socket).unwrap(), false, &socket, None).unwrap();
    (core, id, reports)
}

#[cfg(unix)]
fn reported(reports: &mpsc::Receiver<String>, n: usize) -> Vec<String> {
    let mut seen: Vec<String> = (0..n).map_while(|_| reports.recv_timeout(Duration::from_secs(5)).ok()).collect();
    seen.sort();
    seen
}

/// Live and not ended by losing its holder: left for whoever adopts it next.
#[cfg(unix)]
fn still_live(core: &Core, id: u32) -> bool {
    core.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live() && t.reason.is_none())
}

#[cfg(unix)]
#[test]
fn a_link_whose_reading_fails_reconnects_but_not_twice_in_a_row() {
    let root = crate::test_tmp().join(format!("hc-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "welcome garbage", ""]);
    assert_eq!(
        reported(&reports, 5),
        ["0 closed", "0 hello", "1 closed", "1 hello", "2 no hello"],
        "each failed link closes; the first failure reconnects, the second soon after does not"
    );
    assert!(core.lock().holders.is_empty());
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_the_holder_never_answers_gives_up_and_frees_holder_start() {
    let root = crate::test_tmp().join(format!("hc-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", ""]);
    assert_eq!(reported(&reports, 4), ["0 closed", "0 hello", "1 closed", "1 hello"]);
    let start = Instant::now();
    while core.holder_start.try_lock().is_err() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(core.holder_start.try_lock().is_ok(), "runs and stops can start holders again");
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_whose_handshake_is_done_is_not_cut_however_slow_the_rest() {
    let root = crate::test_tmp().join(format!("hc-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "welcome"]);
    while reports.recv_timeout(Duration::from_secs(5)).unwrap() != "1 hello" {}
    // Adopting waits for this lock: slow, but after the welcome came in time.
    let st = core.lock();
    std::thread::sleep(RELINK_WAIT * 3);
    drop(st);
    let start = Instant::now();
    while core.lock().holders.is_empty() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(RELINK_WAIT * 2);
    assert_eq!(core.lock().holders.len(), 1, "the new link stays");
    assert!(reports.try_iter().all(|r| r != "1 closed"), "and is not cut");
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_that_fails_leaves_the_holders_terminals_live() {
    let root = crate::test_tmp().join(format!("hc-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "garbage"]);
    assert_eq!(reported(&reports, 4), ["0 closed", "0 hello", "1 closed", "1 hello"]);
    assert!(core.lock().holders.is_empty());
    assert!(still_live(&core, id), "its holder still answers: nothing ends");
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn waiting_for_holder_start_does_not_block_the_core_executor() {
    let root = crate::test_tmp().join(format!("hc-holder-start-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let (ready, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let c = core.clone();
    let blocker = std::thread::spawn(move || {
        let _starting = c.holder_start.lock().unwrap();
        ready.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(1));
        // Prevent any real holder from starting, including if the regression stalls the executor.
        c.lock().stopping = true;
    });
    entered.recv().unwrap();
    let c = core.clone();
    let start = tokio::spawn(async move { c.ensure_holder().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let answered_while_starting = !core.lock().stopping;
    let _ = release.send(());
    blocker.join().unwrap();
    assert!(start.await.unwrap().is_err());
    drop(core);
    remove_root(&root);
    assert!(answered_while_starting, "holder startup blocked the core executor");
}

/// Holder threads can keep the core, and so its registry writer, alive a
/// moment after the test drops it: a last snapshot may still land.
fn remove_root(root: impl AsRef<std::path::Path>) {
    let start = Instant::now();
    loop {
        match std::fs::remove_dir_all(root.as_ref()) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("removing {}: {e}", root.as_ref().display()),
        }
    }
}

#[tokio::test]
async fn message_wait_observes_saved_failures_and_recovered_losses() {
    for state in ["blocked", "error", "lost", "startup"] {
        let (core, root) = test_core();
        let parent = {
            let mut st = core.lock();
            let parent = st
                .reg
                .create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0)
                .unwrap();
            let kid = st
                .reg
                .create(
                    crate::terminals::NewTerminal {
                        argv: vec!["sh".into()],
                        parent: Some(crate::terminals::address(parent)),
                        keep: true,
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
            if state == "lost" {
                core.record_finish(&mut st, kid, proto::Exit { code: None, signal: Some(9) }, "holder_lost");
                // The replacement shell is live before the parent asks for the news.
                let t = st.reg.terminals.get_mut(&kid).unwrap();
                t.holder = Some("replacement".into());
                t.reason = None;
                t.signal = None;
            } else if state == "startup" {
                let mut screen = Screen::new(80, 24, 0);
                screen.write(b"\x1b]7501;state=blocked:id=startup/trust\x07\x1b]7501;state=clear:id=startup/trust\x07");
                core.report_status(&mut st, kid, &screen.take_status_reports());
            } else {
                let mut saved = serde_json::to_value(&st.reg.terminals[&kid]).unwrap();
                saved["news"] = json!(1);
                saved["reported"] = json!(true);
                saved["status"] = json!({"state": state});
                saved.as_object_mut().unwrap().remove("failure_news");
                let t = serde_json::from_value(saved).unwrap();
                st.reg.terminals.insert(kid, t);
            }
            parent
        };
        let call = crate::api::Call { core: &core, conn: None, plain: None };
        let parent = crate::terminals::address(parent);
        let r = crate::api::dispatch(
            &call,
            "terminal.wait",
            json!({"terminal": parent, "caller": parent, "children": "messages", "timeout": 0}),
        )
        .await
        .unwrap();
        assert_eq!(r["reason"], "children", "{state}: {r}");
        assert_eq!(r["children"][0]["reason"], if state == "lost" { "exit" } else { "status" }, "{r}");
        if state != "lost" {
            let expected = if state == "startup" { "blocked" } else { state };
            assert_eq!(r["children"][0]["status"], expected, "{r}");
        }
        drop(core);
        remove_root(root);
    }
}

/// What a subscriber hears when a holder whose program reported `tail` while
/// unwatched is adopted after a crash or a failed read (not a handover).
fn status_events_on_crash_adoption(tail: &[u8]) -> Vec<Value> {
    use crate::events::{Filter, Sink};
    use std::sync::atomic::AtomicBool;
    let (core, root) = test_core();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let id = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        let t = st.reg.terminals.get_mut(&id).unwrap();
        t.holder = Some("fake".into());
        t.reported = true;
        t.status = Some(crate::status::Status {
            state: "working".into(),
            kind: None,
            progress: None,
            app: String::new(),
            title: String::new(),
            msg: String::new(),
        });
        core.subscribe(&mut st, Filter::default(), Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
        id
    };
    let welcome = proto::Welcome {
        version: proto::VERSION,
        instance: "fake".into(),
        pid: 0,
        build: crate::client::build_id(),
        login_session: None,
        draining: false,
        previous: "crash".into(),
        terminals: vec![proto::HeldTerminal {
            id,
            pid: 1,
            cols: 80,
            rows: 24,
            exit: None,
            raw_offset: 0,
            saved_offset: 0,
        }],
    };
    {
        let mut st = core.lock();
        core.adopt(&mut st, &welcome, HashMap::from([(id, tail.to_vec())]));
    }
    let mut events = Vec::new();
    while let Ok(line) = rx.try_recv() {
        let msg: Value = serde_json::from_str(&line).unwrap();
        events.push(msg["params"].clone());
    }
    drop(core);
    remove_root(&root);
    events.into_iter().filter(|e| e["type"] == "status").collect()
}

#[test]
fn adopting_a_holder_announces_a_status_its_tail_changed() {
    let events = status_events_on_crash_adoption(b"\x1b]7501;state=working\x1b\\\x1b]7501;state=idle\x1b\\");
    assert_eq!(events.len(), 1, "one status event for the final word, not one per replayed report: {events:?}");
    assert_eq!(events[0]["data"]["status"]["state"], "idle");
    assert!(events[0]["data"]["status_ms"].is_u64(), "status events carry the machine timestamp");
}

#[test]
fn adopting_a_holder_whose_tail_repeats_the_status_announces_nothing() {
    let events = status_events_on_crash_adoption(b"\x1b]7501;state=working\x1b\\");
    assert!(events.is_empty(), "a replay of what subscribers already heard: {events:?}");
}
