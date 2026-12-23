use super::*;

impl AcpConnection {
    /// Droid announces itself with `_meta.factory` in its capabilities.
    pub(super) fn zzed_is_droid(&self) -> bool {
        self.agent_capabilities
            .meta
            .as_ref()
            .is_some_and(|meta| meta.contains_key("factory"))
    }

    /// The body of `fork_session`, with a `meta` for agents that take their fork
    /// point there.
    pub(super) fn zzed_fork_session_with(
        self: Rc<Self>,
        source: &Entity<AcpThread>,
        cursor_id: Option<acp_v2::CursorId>,
        meta: Option<acp::Meta>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<Result<ExistingSession>> {
        let directories = match self.session_directories_from_work_dirs(&work_dirs) {
            Ok(directories) => directories,
            Err(error) => return Task::ready(Err(error)),
        };
        let source = source.read(cx);
        let project = source.project().clone();
        let title = source.title();
        let zzed_caller = zzed_new_session_caller();
        let request = acp::ForkSessionRequest::new(
            acp::SessionId::new(source.session_id().0.clone()),
            directories.cwd,
        )
        .cursor_id(cursor_id.map(|cursor_id| acp::CursorId::new(cursor_id.0)))
        .additional_directories(directories.additional_directories)
        .mcp_servers(self.mcp_servers_for_project(&project, &zzed_caller, cx))
        .meta(meta);
        cx.spawn(async move |cx| {
            // Without replay the first update after the response is our only copy.
            let (_response_applied, applied) = futures::channel::oneshot::channel();
            let response = ordered_response(&self.connection, request, applied).await?;
            let fork_id = acp_v2::SessionId::new(response.session_id.0);
            anyhow::ensure!(
                !self.sessions.borrow().contains_key(&fork_id),
                "Agent returned a session ID that is already registered"
            );
            cx.update(|cx| zzed_bind_caller(&zzed_caller, &fork_id.0, cx));
            if self.supports_load_session() {
                return Ok(ExistingSession::ById(fork_id));
            }

            let (modes, config_options) = config_state(response.modes, response.config_options)?;
            let thread = cx.update(|cx| {
                let thread = self.create_session_thread(fork_id, project, work_dirs, title, cx);
                self.register_session(&thread, None, modes, config_options, None, cx);
                thread
            });
            Ok(ExistingSession::Active(thread))
        })
    }
}
