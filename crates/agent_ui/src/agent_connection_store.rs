use std::rc::{Rc, Weak};

use acp_thread::{AcpThread, AgentConnection, LoadError};
use agent_servers::{AcpConnection, AcpDebugMessage, AcpV2Connection};
use agent_servers::{AgentServer, AgentServerDelegate};
use anyhow::Result;
use collections::HashMap;
use futures::{FutureExt, future::Shared};
use gpui::{App, AppContext, Context, Entity, EventEmitter, SharedString, Subscription, Task};

use project::{AgentServerStore, AgentServersUpdated, Project};
use util::ResultExt as _;
use watch::Receiver;

use crate::Agent;

pub enum AgentConnectionEntry {
    Connecting {
        connect_task: Shared<Task<Result<AgentConnectedState, LoadError>>>,
    },
    Connected(AgentConnectedState),
    Error {
        error: LoadError,
    },
}

#[derive(Clone)]
pub struct AgentConnectedState {
    pub connection: Rc<dyn AgentConnection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
}

impl AgentConnectionEntry {
    pub fn wait_for_connection(&self) -> Shared<Task<Result<AgentConnectedState, LoadError>>> {
        match self {
            AgentConnectionEntry::Connecting { connect_task } => connect_task.clone(),
            AgentConnectionEntry::Connected(state) => Task::ready(Ok(state.clone())).shared(),
            AgentConnectionEntry::Error { error } => Task::ready(Err(error.clone())).shared(),
        }
    }

    pub fn status(&self) -> AgentConnectionStatus {
        match self {
            AgentConnectionEntry::Connecting { .. } => AgentConnectionStatus::Connecting,
            AgentConnectionEntry::Connected(_) => AgentConnectionStatus::Connected,
            AgentConnectionEntry::Error { .. } => AgentConnectionStatus::Disconnected,
        }
    }
}

pub enum AgentConnectionEntryEvent {
    NewVersionAvailable(SharedString),
    LoadingStatusChanged(Option<SharedString>),
}

impl EventEmitter<AgentConnectionEntryEvent> for AgentConnectionEntry {}

#[derive(Clone)]
pub struct ActiveAcpConnection {
    pub agent_id: project::AgentId,
    pub connection: Rc<dyn AgentConnection>,
}

impl ActiveAcpConnection {
    pub fn subscribe_debug_messages(
        &self,
    ) -> Option<(
        Vec<AcpDebugMessage>,
        async_channel::Receiver<AcpDebugMessage>,
    )> {
        if let Some(connection) = self.connection.clone().downcast::<AcpConnection>() {
            Some(connection.subscribe_debug_messages())
        } else {
            self.connection
                .clone()
                .downcast::<AcpV2Connection>()
                .map(|connection| connection.subscribe_debug_messages())
        }
    }
}

pub struct AgentConnectionStore {
    project: Entity<Project>,
    entries: HashMap<Agent, Entity<AgentConnectionEntry>>,
    owned_connections: Vec<Weak<dyn AgentConnection>>,
    session_sync_tasks: Vec<(Weak<dyn AgentConnection>, Task<()>)>,
    shutdown: Option<watch::Sender<()>>,
    _subscriptions: Vec<Subscription>,
}

pub enum SessionDeletionOutcome {
    Deleted,
    Unsupported,
}

impl AgentConnectionStore {
    pub fn delete_session(
        &mut self,
        metadata: &crate::thread_metadata_store::ThreadMetadata,
        preferred_thread: Option<Entity<AcpThread>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<SessionDeletionOutcome>> {
        if !metadata.matches_remote_connection(self.project.read(cx).remote_connection_options(cx))
        {
            return Task::ready(Err(anyhow::anyhow!(
                "The agent connection belongs to a different machine"
            )));
        }
        let Some(session_id) = metadata.session_id.clone() else {
            return Task::ready(Ok(SessionDeletionOutcome::Deleted));
        };
        if self.project.read(cx).is_disconnected(cx) {
            return Task::ready(Err(anyhow::anyhow!("The thread's project is disconnected")));
        }
        let agent = Agent::from(metadata.agent_id.clone());
        let preferred_connection = if let Some(thread) = preferred_thread.as_ref() {
            let thread = thread.read(cx);
            if thread.project() != &self.project
                || thread.connection().agent_id() != metadata.agent_id
                || thread.session_id() != &session_id
            {
                return Task::ready(Err(anyhow::anyhow!(
                    "The agent connection does not belong to the requested thread"
                )));
            }
            let connection = thread.connection().clone();
            if thread.is_observation_closed() {
                self.invalidate_connection(&agent, &connection, cx);
                None
            } else {
                Some(connection)
            }
        } else {
            None
        };
        let source = if preferred_connection.is_some() {
            "thread"
        } else {
            "cache"
        };
        let connection = if let Some(connection) = preferred_connection {
            Task::ready(Ok(AgentConnectedState { connection })).shared()
        } else {
            let server = agent.server(<dyn fs::Fs>::global(cx), agent::ThreadStore::global(cx));
            let entry =
                if self.entries.get(&agent).is_some_and(|entry| {
                    matches!(entry.read(cx), AgentConnectionEntry::Error { .. })
                }) {
                    self.restart_connection(agent.clone(), server, cx)
                } else {
                    self.request_connection(agent.clone(), server, cx)
                };
            entry.read(cx).wait_for_connection()
        };
        let thread_id = metadata.thread_id;
        let store_id = cx.entity_id();
        cx.spawn(async move |this, cx| {
            let state = connection.await?;
            anyhow::ensure!(
                state.connection.agent_id() == agent.id(),
                "The agent connection belongs to a different agent"
            );
            log::info!(
                "Deleting agent session: thread={thread_id:?} session={session_id} store={store_id:?} connection={:p} source={source}",
                Rc::as_ptr(&state.connection),
            );
            let task = cx.update(|cx| {
                let Some(list) = state
                    .connection
                    .session_list(cx)
                    .filter(|list| list.supports_delete())
                else {
                    return None;
                };
                Some(list.delete_session(&session_id, cx))
            });
            let Some(task) = task else {
                return Ok(SessionDeletionOutcome::Unsupported);
            };
            if let Err(error) = task.await {
                let disconnected = error
                    .downcast_ref::<agent_client_protocol::Error>()
                    .is_some_and(|error| {
                        agent_client_protocol::is_incoming_transport_closed(error)
                            || agent_client_protocol::is_connection_terminated(error)
                    });
                if disconnected {
                    this.update(cx, |this, cx| {
                        this.invalidate_connection(&agent, &state.connection, cx);
                    })
                    .log_err();
                    if let Some(thread) = preferred_thread {
                        thread.update(cx, |thread, cx| {
                            if Rc::ptr_eq(thread.connection(), &state.connection) {
                                thread.handle_connection_lost(cx);
                            }
                        });
                    }
                }
                log::warn!(
                    "Agent session deletion failed: thread={thread_id:?} session={session_id} store={store_id:?} connection={:p}: {error:#}",
                    Rc::as_ptr(&state.connection),
                );
                return Err(error);
            }
            log::info!(
                "Deleted agent session: thread={thread_id:?} session={session_id} store={store_id:?}"
            );
            Ok(SessionDeletionOutcome::Deleted)
        })
    }

    fn invalidate_connection(
        &mut self,
        agent: &Agent,
        connection: &Rc<dyn AgentConnection>,
        cx: &mut Context<Self>,
    ) {
        let matches = self.entries.get(agent).is_some_and(|entry| {
            let state = match entry.read(cx) {
                AgentConnectionEntry::Connected(state) => Some(state),
                AgentConnectionEntry::Connecting { connect_task } => {
                    connect_task.peek().and_then(|result| result.as_ref().ok())
                }
                AgentConnectionEntry::Error { .. } => None,
            };
            state.is_some_and(|state| Rc::ptr_eq(&state.connection, connection))
        });
        // A failed request can complete after another view has already reconnected.
        if matches {
            self.entries.remove(agent);
            cx.notify();
        }
    }

    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let subscription = cx.subscribe(&agent_server_store, Self::handle_agent_servers_updated);
        let (shutdown, _) = watch::channel(());
        cx.on_release(|this, _| this.shutdown_connections())
            .detach();
        let quit = cx.on_app_quit(|this, _| {
            this.shutdown_connections();
            async {}
        });
        Self {
            project,
            entries: HashMap::default(),
            owned_connections: Vec::new(),
            session_sync_tasks: Vec::new(),
            shutdown: Some(shutdown),
            _subscriptions: vec![subscription, quit],
        }
    }

    fn shutdown_connections(&mut self) {
        drop(self.shutdown.take());
        self.session_sync_tasks.clear();
        // Cache replacement must not hide a connection retained by an older view or receipt.
        for connection in self
            .owned_connections
            .drain(..)
            .filter_map(|owner| owner.upgrade())
        {
            connection.shutdown();
        }
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn entry(&self, key: &Agent) -> Option<&Entity<AgentConnectionEntry>> {
        self.entries.get(key)
    }

    pub fn connection_status(&self, key: &Agent, cx: &App) -> AgentConnectionStatus {
        self.entries
            .get(key)
            .map(|entry| entry.read(cx).status())
            .unwrap_or(AgentConnectionStatus::Disconnected)
    }

    pub fn agent_version(&self, key: &Agent, cx: &App) -> Option<SharedString> {
        match self.entries.get(key)?.read(cx) {
            AgentConnectionEntry::Connected(state) => state.connection.agent_version(),
            AgentConnectionEntry::Connecting { .. } | AgentConnectionEntry::Error { .. } => None,
        }
    }

    pub fn active_acp_connections(&self, cx: &App) -> Vec<ActiveAcpConnection> {
        self.entries
            .values()
            .filter_map(|entry| match entry.read(cx) {
                AgentConnectionEntry::Connected(state) => {
                    let connection = state.connection.clone();
                    let concrete = connection.clone().into_any();
                    (concrete.is::<AcpConnection>() || concrete.is::<AcpV2Connection>()).then(
                        || ActiveAcpConnection {
                            agent_id: connection.agent_id(),
                            connection,
                        },
                    )
                }
                AgentConnectionEntry::Connecting { .. } | AgentConnectionEntry::Error { .. } => {
                    None
                }
            })
            .collect()
    }

    pub fn restart_connection(
        &mut self,
        key: Agent,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentConnectionEntry> {
        if let Some(entry) = self.entries.get(&key) {
            if matches!(entry.read(cx), AgentConnectionEntry::Connecting { .. }) {
                return entry.clone();
            }
        }

        self.entries.remove(&key);
        self.request_connection(key, server, cx)
    }

    pub fn request_connection(
        &mut self,
        key: Agent,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentConnectionEntry> {
        if let Some(entry) = self.entries.get(&key) {
            return entry.clone();
        }

        let (mut new_version_rx, mut loading_status_rx, connect_task) =
            self.start_connection(server, cx);
        let connect_task = connect_task.shared();

        let entry = cx.new(|_cx| AgentConnectionEntry::Connecting {
            connect_task: connect_task.clone(),
        });

        self.entries.insert(key.clone(), entry.clone());
        cx.notify();

        cx.spawn({
            let key = key.clone();
            let entry = entry.downgrade();
            async move |this, cx| match connect_task.await {
                Ok(connected_state) => {
                    this.update(cx, move |this, cx| {
                        if this.entries.get(&key) != entry.upgrade().as_ref() {
                            return;
                        }

                        entry
                            .update(cx, move |entry, cx| {
                                if let AgentConnectionEntry::Connecting { .. } = entry {
                                    *entry = AgentConnectionEntry::Connected(connected_state);
                                    cx.notify();
                                }
                            })
                            .ok();
                        cx.notify();
                    })
                    .ok();
                }
                Err(error) => {
                    this.update(cx, move |this, cx| {
                        if this.entries.get(&key) != entry.upgrade().as_ref() {
                            return;
                        }

                        entry
                            .update(cx, move |entry, cx| {
                                if let AgentConnectionEntry::Connecting { .. } = entry {
                                    *entry = AgentConnectionEntry::Error { error };
                                    cx.notify();
                                }
                            })
                            .ok();
                        this.entries.remove(&key);
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();

        cx.spawn({
            let key = key.clone();
            let entry = entry.downgrade();
            async move |this, cx| {
                while let Ok(version) = new_version_rx.recv().await {
                    let Some(version) = version else {
                        continue;
                    };

                    this.update(cx, move |this, cx| {
                        if this.entries.get(&key) != entry.upgrade().as_ref() {
                            return;
                        }

                        entry
                            .update(cx, move |_entry, cx| {
                                cx.emit(AgentConnectionEntryEvent::NewVersionAvailable(
                                    version.into(),
                                ));
                            })
                            .ok();
                        this.entries.remove(&key);
                        cx.notify();
                    })
                    .ok();
                    break;
                }
            }
        })
        .detach();

        cx.spawn({
            let entry = entry.downgrade();
            async move |this, cx| {
                while let Ok(status) = loading_status_rx.recv().await {
                    let status = status.map(SharedString::from);
                    let key = key.clone();
                    let entry = entry.clone();
                    this.update(cx, move |this, cx| {
                        if this.entries.get(&key) != entry.upgrade().as_ref() {
                            return;
                        }

                        entry
                            .update(cx, move |_entry, cx| {
                                cx.emit(AgentConnectionEntryEvent::LoadingStatusChanged(status));
                            })
                            .ok();
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();

        entry
    }

    fn handle_agent_servers_updated(
        &mut self,
        store: Entity<AgentServerStore>,
        _: &AgentServersUpdated,
        cx: &mut Context<Self>,
    ) {
        let store = store.read(cx);
        self.entries.retain(|key, _| match key {
            Agent::NativeAgent => true,
            Agent::Custom { id } => store.external_agents.contains_key(id),
            #[cfg(any(test, feature = "test-support"))]
            Agent::Stub => true,
        });
        cx.notify();
    }

    fn start_connection(
        &self,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> (
        Receiver<Option<String>>,
        Receiver<Option<String>>,
        Task<Result<AgentConnectedState, LoadError>>,
    ) {
        let (new_version_tx, new_version_rx) = watch::channel::<Option<String>>(None);
        let (loading_status_tx, loading_status_rx) = watch::channel::<Option<String>>(None);

        let agent_server_store = self.project.read(cx).agent_server_store().clone();
        let delegate = AgentServerDelegate::new(
            agent_server_store,
            Some(new_version_tx),
            Some(loading_status_tx),
        );

        let shutdown = self.shutdown.as_ref().map(watch::Sender::receiver);
        let connect_task =
            shutdown.map(|shutdown| (server.connect(delegate, self.project.clone(), cx), shutdown));
        let connect_task = cx.spawn(async move |this, cx| {
            let owner_released = || LoadError::Other("Agent connection owner was released".into());
            let Some((connect_task, mut shutdown)) = connect_task else {
                return Err(owner_released());
            };
            let stopped = shutdown.changed();
            futures::pin_mut!(stopped);
            let result = match futures::future::select(connect_task, stopped).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(_) => return Err(owner_released()),
            };
            let connection = result.map_err(|error| match error.downcast::<LoadError>() {
                Ok(error) => error,
                Err(error) => LoadError::Other(error.to_string().into()),
            })?;
            let registered = this
                .update(cx, |this, cx| {
                    if this.shutdown.is_none() {
                        return false;
                    }
                    this.owned_connections
                        .retain(|connection| connection.strong_count() > 0);
                    this.owned_connections.push(Rc::downgrade(&connection));
                    if let Some(task) =
                        crate::mux_session_sync::watch(&connection, &this.project, cx)
                    {
                        this.session_sync_tasks
                            .retain(|(connection, _)| connection.strong_count() > 0);
                        this.session_sync_tasks
                            .push((Rc::downgrade(&connection), task));
                    }
                    true
                })
                .is_ok_and(|registered| registered);
            if !registered {
                connection.shutdown();
                return Err(owner_released());
            }
            Ok(AgentConnectedState { connection })
        });
        (new_version_rx, loading_status_rx, connect_task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_view::tests::{StubAgentServer, init_test};
    use crate::thread_metadata_store::ThreadMetadata;
    use acp_thread::StubAgentConnection;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use std::{
        any::Any,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    fn deletion_metadata(project: &Entity<Project>, cx: &App) -> ThreadMetadata {
        ThreadMetadata {
            thread_id: crate::ThreadId::new(),
            session_id: Some("session-to-delete".into()),
            agent_id: Agent::Stub.id(),
            title: None,
            title_override: None,
            updated_at: chrono::Utc::now(),
            created_at: None,
            interacted_at: None,
            worktree_paths: project.read(cx).worktree_paths(cx),
            archived: false,
            remote_connection: project.read(cx).remote_connection_options(cx).cloned(),
        }
    }

    #[gpui::test]
    async fn test_delete_session_uses_thread_connection(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            agent::ThreadStore::init_global(cx);
        });
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        let stale = StubAgentConnection::new().with_session_deletion();
        let current = StubAgentConnection::new().with_session_deletion();
        let connection: Rc<dyn AgentConnection> = Rc::new(current.clone());
        let thread = cx
            .update(|cx| {
                connection.new_session(
                    project.clone(),
                    util::path_list::PathList::new(&[Path::new("/project")]),
                    cx,
                )
            })
            .await
            .expect("current session");
        let stale_entry = store.update(cx, |store, cx| {
            let entry = cx.new(|_| {
                AgentConnectionEntry::Connected(AgentConnectedState {
                    connection: Rc::new(stale.clone()),
                })
            });
            store.entries.insert(Agent::Stub, entry.clone());
            entry
        });
        let metadata = cx.read(|cx| {
            let mut metadata = deletion_metadata(&project, cx);
            metadata.session_id = Some(thread.read(cx).session_id().clone());
            metadata
        });
        let mut wrong_session = metadata.clone();
        wrong_session.session_id = Some("another-session".into());
        let mut wrong_agent = metadata.clone();
        wrong_agent.agent_id = "another-agent".into();
        for mismatched in [wrong_session, wrong_agent] {
            assert!(
                store
                    .update(cx, |store, cx| {
                        store.delete_session(&mismatched, Some(thread.clone()), cx)
                    })
                    .await
                    .is_err()
            );
        }
        assert!(current.deleted_sessions().is_empty());
        assert!(stale.deleted_sessions().is_empty());
        let outcome = store
            .update(cx, |store, cx| {
                store.delete_session(&metadata, Some(thread), cx)
            })
            .await
            .expect("delete on the current connection");
        assert!(matches!(outcome, SessionDeletionOutcome::Deleted));
        assert_eq!(
            current.deleted_sessions(),
            metadata.session_id.into_iter().collect::<Vec<_>>()
        );
        assert!(stale.deleted_sessions().is_empty());
        store.read_with(cx, |store, _| {
            assert_eq!(store.entry(&Agent::Stub), Some(&stale_entry))
        });
    }

    #[gpui::test]
    async fn test_delete_session_disconnect_preserves_replacement(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            agent::ThreadStore::init_global(cx);
        });
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        for (initially_connecting, replacement_status) in [
            (false, None),
            (true, None),
            (false, Some(false)),
            (false, Some(true)),
        ] {
            let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
            let failed = StubAgentConnection::new().with_session_deletion();
            failed.set_next_delete_error(
                anyhow::Error::from(crate::test_support::delete_session_transport_error().await)
                    .context("deleting session"),
            );
            let metadata = cx.read(|cx| deletion_metadata(&project, cx));
            let deletion = store.update(cx, |store, cx| {
                let entry = cx.new(|_| {
                    let state = AgentConnectedState {
                        connection: Rc::new(failed.clone()),
                    };
                    if initially_connecting {
                        AgentConnectionEntry::Connecting {
                            connect_task: Task::ready(Ok(state)).shared(),
                        }
                    } else {
                        AgentConnectionEntry::Connected(state)
                    }
                });
                store.entries.insert(Agent::Stub, entry);
                store.delete_session(&metadata, None, cx)
            });
            let replacement = replacement_status.map(|connecting| {
                store.update(cx, |store, cx| {
                    let state = AgentConnectedState {
                        connection: Rc::new(StubAgentConnection::new()),
                    };
                    let entry = cx.new(|_| {
                        if connecting {
                            AgentConnectionEntry::Connecting {
                                connect_task: Task::ready(Ok(state)).shared(),
                            }
                        } else {
                            AgentConnectionEntry::Connected(state)
                        }
                    });
                    store.entries.insert(Agent::Stub, entry.clone());
                    entry
                })
            });
            assert!(deletion.await.is_err());
            store.read_with(cx, |store, _| {
                assert_eq!(store.entry(&Agent::Stub), replacement.as_ref());
            });
            assert!(failed.deleted_sessions().is_empty());
            assert_eq!(failed.shutdown_calls(), 0);
        }
    }

    #[gpui::test]
    async fn test_delete_session_business_error_keeps_connection(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            agent::ThreadStore::init_global(cx);
        });
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        let connection = StubAgentConnection::new().with_session_deletion();
        connection.set_next_delete_error(anyhow::anyhow!("permission denied"));
        let metadata = cx.read(|cx| deletion_metadata(&project, cx));
        let entry = store.update(cx, |store, cx| {
            let entry = cx.new(|_| {
                AgentConnectionEntry::Connected(AgentConnectedState {
                    connection: Rc::new(connection.clone()),
                })
            });
            store.entries.insert(Agent::Stub, entry.clone());
            entry
        });
        assert!(
            store
                .update(cx, |store, cx| store.delete_session(&metadata, None, cx))
                .await
                .is_err()
        );
        store.read_with(cx, |store, _| {
            assert_eq!(store.entry(&Agent::Stub), Some(&entry))
        });
        assert!(connection.deleted_sessions().is_empty());
    }

    #[gpui::test]
    async fn test_connection_owner_shutdown_includes_replaced_connections(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        for quitting in [false, true] {
            let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
            let original = StubAgentConnection::new();
            let replacement = StubAgentConnection::new();
            let entry = store.update(cx, |store, cx| {
                store.request_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(original.clone())),
                    cx,
                )
            });
            let observer = entry.read_with(cx, |entry, _| entry.wait_for_connection());
            let connected = observer.await.expect("connected");
            cx.run_until_parked();
            let other_view = connected.clone();
            drop(connected);
            assert_eq!(
                original.shutdown_calls(),
                0,
                "one observer is not the owner"
            );
            let replacement_entry = store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(replacement.clone())),
                    cx,
                )
            });
            let connected = replacement_entry
                .read_with(cx, |entry, _| entry.wait_for_connection())
                .await
                .expect("replacement connected");
            cx.run_until_parked();
            assert_eq!(
                original.shutdown_calls(),
                0,
                "restart preserves older views"
            );
            if quitting {
                cx.update(|cx| cx.shutdown());
                assert_eq!(original.shutdown_calls(), 1);
                assert_eq!(replacement.shutdown_calls(), 1);
                let late = store.update(cx, |store, cx| {
                    store.restart_connection(
                        Agent::Stub,
                        Rc::new(StubAgentServer::new(StubAgentConnection::new())),
                        cx,
                    )
                });
                assert!(
                    late.read_with(cx, |entry, _| entry.wait_for_connection())
                        .await
                        .is_err(),
                    "an ended owner cannot start another connection"
                );
            }
            drop(store);
            cx.update(|_| ());
            cx.run_until_parked();
            assert_eq!(original.shutdown_calls(), 1);
            assert_eq!(replacement.shutdown_calls(), 1);
            assert!(original.take_close_session_calls().is_empty());
            assert!(replacement.take_close_session_calls().is_empty());
            drop(other_view);
            drop(connected);
        }
    }

    struct PendingAgentServer {
        started: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl AgentServer for PendingAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> project::AgentId {
            "pending".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            cx: &mut App,
        ) -> Task<Result<Rc<dyn AgentConnection>>> {
            let started = self.started.clone();
            let dropped = self.dropped.clone();
            cx.foreground_executor().spawn(async move {
                let _guard = util::defer(move || dropped.store(true, Ordering::SeqCst));
                started.store(true, Ordering::SeqCst);
                futures::future::pending().await
            })
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_connection_owner_shutdown_cancels_pending_startup(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        for quitting in [false, true] {
            let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
            let started = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let entry = store.update(cx, |store, cx| {
                store.request_connection(
                    Agent::Stub,
                    Rc::new(PendingAgentServer {
                        started: started.clone(),
                        dropped: dropped.clone(),
                    }),
                    cx,
                )
            });
            let pending = entry.read_with(cx, |entry, _| entry.wait_for_connection());
            cx.run_until_parked();
            assert!(started.load(Ordering::SeqCst));
            if quitting {
                cx.update(|cx| cx.shutdown());
            } else {
                drop(store);
                cx.update(|_| ());
            }
            assert!(pending.await.is_err());
            cx.run_until_parked();
            assert!(dropped.load(Ordering::SeqCst));
        }
        let store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        let connection = StubAgentConnection::new();
        let entry = store.update(cx, |store, cx| {
            store.request_connection(
                Agent::Stub,
                Rc::new(StubAgentServer::new(connection.clone())),
                cx,
            )
        });
        let pending = entry.read_with(cx, |entry, _| entry.wait_for_connection());
        drop(store);
        cx.update(|_| ());
        assert!(
            pending.await.is_err(),
            "late success cannot outlive its owner"
        );
        assert_eq!(connection.shutdown_calls(), 1);
    }
}
