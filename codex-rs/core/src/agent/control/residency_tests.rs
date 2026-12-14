use super::ThreadEvictionOutcome;
use super::ThreadEvictionPolicy;
use super::V2ResidencySlot;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::agent::LocalAgentControl;
use crate::codex_thread::CodexThread;
use crate::config::Config;
use crate::config::test_config;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::thread_manager::ThreadManagerState;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn residency_slot_reservation_unloads_oldest_idle_v2_agent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_completed(first.thread.as_ref()).await;

    // Public message submission must honor the same eviction gate as MAv2 sends.
    let eviction_gate = Arc::clone(&first.thread.residency_gate).write_owned().await;
    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker_1").unwrap(),
        Vec::new(),
        "queued notice".into(),
        /*trigger_turn*/ false,
    );
    let delivery = first.thread.submit(Op::InterAgentCommunication {
        communication: communication.clone(),
        start_options: Default::default(),
    });
    let injected = (0..=SUBMISSION_CHANNEL_CAPACITY)
        .map(|index| {
            let mut message = communication.clone();
            message.content = format!("injected notice {index}");
            message
        })
        .collect::<Vec<_>>();
    let injection = first.thread.inject_response_items(
        injected
            .iter()
            .map(InterAgentCommunication::to_model_input_item)
            .collect(),
    );
    tokio::pin!(delivery);
    tokio::pin!(injection);
    assert!(futures::poll!(delivery.as_mut()).is_pending());
    assert!(futures::poll!(injection.as_mut()).is_pending());
    drop(eviction_gate);
    delivery.await.expect("submit after eviction gate releases");
    // Drain each accepted prefix while the batch yields, then attempt capacity eviction.
    loop {
        tokio::task::yield_now().await;
        tokio::task::consume_budget().await;
        if let std::task::Poll::Ready(result) = futures::poll!(injection.as_mut()) {
            result.expect("inject after eviction gate releases");
            break;
        }
        first
            .thread
            .update_thread_settings(ThreadSettingsOverrides::default())
            .await
            .expect("dispatch the accepted prefix");
        assert_eq!(
            state
                .try_evict_v2_thread(
                    Arc::clone(&first.thread),
                    &membership,
                    ThreadEvictionPolicy::Standard
                )
                .await
                .unwrap(),
            ThreadEvictionOutcome::Busy,
        );
    }
    first
        .thread
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await
        .expect("dispatch queued notice before eviction");

    // Passive progress observers must not cause the session to discard a running
    // hook. Explicit capacity pressure below still uses the standard eviction policy.
    first
        .thread
        .session
        .hooks()
        .schedule_async_task(std::future::pending());
    assert_eq!(
        manager
            .try_evict_v2_thread_with_policy(
                Arc::clone(&first.thread),
                ThreadEvictionPolicy::PreserveSessionState,
            )
            .await
            .unwrap(),
        ThreadEvictionOutcome::Busy,
    );

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let retained = first
        .thread
        .session
        .services
        .local_agent_runtime
        .mailboxes
        .take(first.thread_id, |_| true);
    let expected = std::iter::once(communication)
        .chain(injected)
        .map(Into::into)
        .collect::<Vec<_>>();
    assert_eq!(retained, expected);
    let second = spawn_v2_subagent(&control, &state, config, root.thread_id, second_slot).await;

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
}

#[tokio::test]
async fn interrupted_v2_agent_is_lost_after_residency_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_interrupted(first.thread.as_ref()).await;

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first interrupted idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let second = spawn_v2_subagent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        second_slot,
    )
    .await;
    mark_thread_completed(second.thread.as_ref()).await;

    let err = control
        .ensure_v2_agent_loaded(config, first.thread_id, /*parent*/ None)
        .await
        .expect_err("evicted interrupted agent should stay lost");
    match err.details() {
        CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
        _ => panic!("expected ThreadNotFound, got {err:?}"),
    }

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
}

#[tokio::test]
async fn completed_v2_agent_evicts_after_idle_delay_and_retains_reload_state() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let _ = config.features.enable(Feature::Sqlite);
    config.multi_agent_v2.max_concurrent_threads_per_session = 4;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = root
        .thread
        .session
        .services
        .local_agent_runtime
        .control(root.thread.session.session_id());
    control.runtime.register_session_root(root.thread_id, None);
    let child_path = AgentPath::try_from("/root/worker_idle").unwrap();
    let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });
    let child_id = control
        .spawn_agent(config.clone(), Vec::new(), Some(source))
        .await
        .expect("spawn registered v2 child");
    let child_thread = manager.get_thread(child_id).await.expect("loaded child");
    mark_thread_completed(child_thread.as_ref()).await;
    drop(child_thread);

    control.schedule_completed_idle_eviction(child_id, Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(200)).await;

    match manager.get_thread(child_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, child_id),
            _ => panic!("expected idle-evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected idle-evicted thread to be missing"),
    }
    let listed = control
        .list_agents(&SessionSource::Cli, None)
        .await
        .expect("list agents");
    assert!(
        listed.iter().all(|agent| agent.thread_id != child_id),
        "idle-evicted completed child should not remain in live list_agents"
    );
    assert!(
        control.runtime.registry.evicted_environments(child_id).is_some(),
        "idle eviction must retain EvictedEnvironments for transparent follow-up reload"
    );
}

#[tokio::test]
async fn completed_v2_agent_idle_eviction_cancels_when_touched() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 4;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control.runtime.upgrade().expect("thread manager live");
    let membership = control.runtime.admit_start().expect("admit residency work");
    let slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("reserve slot");
    let child = spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, slot).await;
    mark_thread_completed(child.thread.as_ref()).await;

    control.schedule_completed_idle_eviction(child.thread_id, Duration::from_millis(80));
    tokio::time::sleep(Duration::from_millis(20)).await;
    control.runtime.touch_v2_recipient(child.thread.as_ref());
    tokio::time::sleep(Duration::from_millis(120)).await;

    assert!(
        manager.get_thread(child.thread_id).await.is_ok(),
        "touching a completed worker before the idle deadline must cancel pending idle eviction"
    );
}

#[tokio::test]
async fn interrupted_v2_agent_is_not_auto_evicted_by_idle_timer() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 4;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control.runtime.upgrade().expect("thread manager live");
    let membership = control.runtime.admit_start().expect("admit residency work");
    let slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("reserve slot");
    let child = spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, slot).await;
    mark_thread_interrupted(child.thread.as_ref()).await;

    control.schedule_completed_idle_eviction(child.thread_id, Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        manager.get_thread(child.thread_id).await.is_ok(),
        "interrupted worker must not be auto-evicted by completed idle timer"
    );
}

async fn spawn_v2_subagent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    slot: V2ResidencySlot,
) -> crate::thread_manager::NewThread {
    let worker = state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    "worker".to_string(),
                ))),
                thread_source: Some(ThreadSource::Subagent),
                reserved_thread_id: Some(slot.thread_id),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 subagent");
    slot.commit();
    worker
}

async fn mark_thread_completed(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn mark_thread_interrupted(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(turn.sub_id.clone()),
                client_turn_id: None,
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn clear_active_turn(thread: &CodexThread) {
    // The fixture has no task runner to clear the turn after the terminal event.
    *thread.session.active_turn.lock().await = None;
}
