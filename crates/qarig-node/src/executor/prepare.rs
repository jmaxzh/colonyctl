//! Preparing an attempt and accepting it: the admission checks, everything that has to be
//! ready before the agent may start, and the commit of `launching` with `job_accepted`.

use qarig_protocol::node::limits::MAX_COMMANDS;
use qarig_runtimes::CommandRuntime;

use super::*;
use crate::files::{self, Code};
use crate::fprint::Place;
use crate::worktree::Version;

/// What preparing an attempt produced.
pub(super) struct Prepared {
    pub(super) runtime: Arc<dyn Runtime>,
    pub(super) spec: JobSpec,
    pub(super) dir: JobDir,
    pub(super) plan: LaunchPlan,
    /// The commit checked out for a `git_worktree` workspace.
    pub(super) commit: Option<String>,
    /// The repository of the working directory, as it was before the agent ran.
    pub(super) place: Place,
    /// The attempt's telemetry endpoint; dropping it closes the endpoint.
    pub(super) telemetry: Option<Registration>,
    /// The attempt's side of the report service, for a job with checks.
    pub(super) reports: Option<report::Registration>,
    pub(super) question_wait: Option<Duration>,
}

pub(super) enum PrepareEnd {
    Ready(Box<Prepared>),
    Rejected(Rejection),
    Stopped,
}

/// The `job_rejected` reason for a runtime error while preparing.
fn runtime_rejection(error: &RuntimeError) -> Rejection {
    let reason = error.reject_reason().unwrap_or(match error {
        RuntimeError::NotImplemented(_) => RejectReason::RuntimeUnavailable,
        RuntimeError::Io { .. } => RejectReason::WorkspaceUnavailable,
        _ => RejectReason::InvalidRequest,
    });
    Rejection::new(reason, error.to_string())
}

/// What an agent that goes on with earlier work is told of where it is.
fn place_of_work(dir: &std::path::Path, commit: Option<&str>) -> String {
    let mut text = format!("\n\n---\nYou work in `{}` again.", dir.display());
    if let Some(commit) = commit {
        text.push_str(&format!(
            " Commit {commit} is checked out there now; what you saw of the files before may be out of date."
        ));
    }
    text.push('\n');
    text
}

/// How long the job's agent may wait for answers.
fn question_wait(command: &StartJob) -> Option<Duration> {
    command
        .question_wait_s
        .filter(|s| *s > 0)
        .map(|s| Duration::from_secs(u64::from(s)))
}

impl Executor {
    /// Capacity and disk checks before preparing.
    pub(super) fn admission(&self, command: bool) -> Option<Rejection> {
        // Commands and agents do not take each other's places.
        let active = self
            .attempts()
            .values()
            .filter(|a| a.is_active() && a.command == command)
            .count();
        let max = if command {
            MAX_COMMANDS
        } else {
            self.ctx.config.node.max_parallel
        };
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        if active >= max {
            return Some(Rejection::new(
                RejectReason::Capacity,
                format!("this node runs {active} of {max} attempts already"),
            ));
        }
        if self.ctx.disk_low(&self.ctx.data_dir) {
            return Some(Rejection::new(
                RejectReason::DiskFull,
                "the data directory's disk is below its free-space watermark",
            ));
        }
        None
    }

    /// Preparation: nothing runs, every failure is a rejection.
    pub(super) async fn prepare(&self, command: &StartJob) -> Result<Prepared, Rejection> {
        let config = &self.ctx.config;
        policy::check_definition(config, &command.agent, self.ctx.commands)?;
        let runtime_id = &command.agent.definition.runtime;
        let is_command = *runtime_id == RuntimeId::Command;
        let runtime = if is_command {
            Some(Arc::new(CommandRuntime) as Arc<dyn Runtime>)
        } else {
            self.ctx.runtimes.get(runtime_id)
        };
        let runtime = runtime.ok_or_else(|| {
            Rejection::new(
                RejectReason::RuntimeUnavailable,
                format!("runtime `{runtime_id}` is not available on this node"),
            )
        })?;
        let info = runtime.detect().await;
        if !info.installed {
            return Err(Rejection::new(
                RejectReason::RuntimeUnavailable,
                format!(
                    "runtime `{runtime_id}` is not installed{}",
                    info.warnings
                        .first()
                        .map(|w| format!(": {w}"))
                        .unwrap_or_default()
                ),
            ));
        }
        if info.login == LoginState::LoggedOut {
            return Err(Rejection::new(
                RejectReason::RuntimeNotLoggedIn,
                format!("runtime `{runtime_id}` is not logged in"),
            ));
        }
        let skills = &command.agent.definition.skills;
        if !skills.is_empty() && !runtime.capabilities().skills {
            // The hub offers such jobs only to nodes that report skills for the runtime.
            let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
            return Err(Rejection::new(
                RejectReason::UnsupportedOption,
                format!(
                    "runtime `{runtime_id}` does not run skills on this node; the agent uses: {}",
                    names.join(", ")
                ),
            ));
        }
        if !command.checks.is_empty()
            && command
                .agent
                .definition
                .mcp
                .contains_key(report::SERVER_NAME)
        {
            return Err(Rejection::new(
                RejectReason::InvalidRequest,
                format!(
                    "the MCP server name `{}` is qarig's own in a job with checks",
                    report::SERVER_NAME
                ),
            ));
        }
        let fork = self.earlier_session(command)?;
        let own_worktree = matches!(command.workspace, WorkspaceSpec::GitWorktree { .. });
        if !own_worktree && (command.code.is_some() || !command.files.is_empty()) {
            return Err(Rejection::new(
                RejectReason::InvalidRequest,
                "code and files go only into a worktree of the job's own",
            ));
        }
        let (working_dir, commit) = self.workspace(command).await?;
        let place = self.place(command, &working_dir).await;
        let files = files::bring(&self.ctx, command, &working_dir).await?;
        let held = self.held_resources(Some(command.lease_epoch));
        policy::take_resources(config, self.screen_locked(), &command.resources, &held).await?;

        let dir = JobDir::for_attempt(
            &self.ctx.data_dir,
            command.job,
            command.attempt,
            command.lease_epoch,
        );
        // Waits while cleaning up removes what an earlier run of the node left there.
        let creating = self.ctx.worktrees.dirs.lock(dir.path()).await;
        dir.create().map_err(|e| runtime_rejection(&e))?;
        let dir_path = dir.path().to_string_lossy().into_owned();
        let recorded = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO job_dirs (path, lease_epoch, job, attempt, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT DO UPDATE SET removed_at_ms = NULL",
                params![
                    dir_path,
                    epoch_i64(command.lease_epoch),
                    i64::try_from(command.job.get()).unwrap_or(i64::MAX),
                    command.attempt.get(),
                    now_ms()
                ],
            )
        });
        if let Err(e) = recorded {
            return Err(Rejection::new(
                RejectReason::WorkspaceUnavailable,
                format!("cannot record the job directory: {e}"),
            ));
        }
        drop(creating);
        // Into `skills/<name>/`, where the runtime finds them.
        bundle::install(&self.ctx, command, &dir).await?;
        let marker = self.ctx.store.marker(command.lease_epoch);
        let receiver = self.ctx.telemetry.as_ref().filter(|_| !is_command);
        let telemetry = receiver.map(|receiver| {
            let owner = otlp::Owner {
                job: command.job,
                attempt: command.attempt,
                epoch: command.lease_epoch,
            };
            receiver.register(owner, &dir, runtime.telemetry())
        });
        let endpoint = telemetry.as_ref().map(Registration::endpoint);
        let mut spec = JobSpec::from_start_job(command, working_dir, endpoint, marker);
        spec.fork = fork;
        if command.continues.is_some() && !is_command {
            spec.prompt
                .push_str(&place_of_work(&spec.working_dir, commit.as_deref()));
        }
        if !is_command {
            spec.prompt
                .push_str(&files::instructions(command, files.as_deref()));
        }
        let reports = self.open_reports(command, &mut spec, &place, &dir)?;
        let plan = runtime
            .prepare(&spec, &dir)
            .await
            .map_err(|e| runtime_rejection(&e))?;
        dir.write_plan(&plan).map_err(|e| runtime_rejection(&e))?;
        let secrets_path = self.ctx.data_dir.join(SECRETS_FILE_NAME);
        let secrets = FileSecrets::load(&secrets_path)
            .map_err(|e| Rejection::new(RejectReason::InvalidRequest, e.to_string()))?;
        for name in secrets.names() {
            if let Some(value) = qarig_runtimes::SecretSource::secret(&secrets, name) {
                self.ctx.redactor().add(&value);
            }
        }
        let plan = plan
            .resolve_secrets(&secrets, self.ctx.redactor())
            .map_err(|e| runtime_rejection(&e))?;
        Ok(Prepared {
            runtime,
            spec,
            dir,
            plan,
            commit,
            place,
            telemetry,
            reports,
            question_wait: question_wait(command),
        })
    }

    /// For a job with checks: opens the attempt's URL of the report service, adds it to the
    /// job's MCP servers and tells the agent in the prompt how to report.
    fn open_reports(
        &self,
        command: &StartJob,
        spec: &mut JobSpec,
        place: &Place,
        dir: &JobDir,
    ) -> Result<Option<report::Registration>, Rejection> {
        if command.checks.is_empty() {
            return Ok(None);
        }
        let Some(server) = &self.ctx.reports else {
            return Err(Rejection::new(
                RejectReason::UnsupportedOption,
                "the report service of this node is not running, so results cannot be reported",
            ));
        };
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        // Only in a worktree of the job's own: nothing is written into a directory of the
        // machine's owner.
        let evidence = match &command.workspace {
            WorkspaceSpec::GitWorktree { .. } => report::make_evidence_dir(&spec.working_dir, ids)
                .map_err(|e| tracing::warn!(error = %e, "cannot make a place for evidence"))
                .ok(),
            _ => None,
        };
        let registration = server.register(report::Setup {
            ctx: self.ctx.clone(),
            ids,
            checks: command.checks.clone(),
            working_dir: spec.working_dir.clone(),
            place: place.clone(),
            copies: dir.path().join(report::EVIDENCE_DIR_NAME),
            anywhere: command.agent.definition.permissions == Permissions::FullAccess,
            question_wait: question_wait(command),
        });
        spec.agent.definition.mcp.insert(
            report::SERVER_NAME.to_owned(),
            SnapshotMcpServer {
                url: Some(registration.url().to_owned()),
                ..SnapshotMcpServer::default()
            },
        );
        spec.prompt.push_str(&report::instructions(
            &command.checks,
            evidence.as_deref(),
            question_wait(command).is_some(),
        ));
        if self.takes_desktop(command) {
            spec.prompt.push_str(report::ON_A_LOCKED_SCREEN);
        }
        Ok(Some(registration))
    }

    /// The code that came along with the job, fetched from the hub.
    async fn code(&self, command: &StartJob) -> Result<Option<Code>, Rejection> {
        match &command.code {
            Some(code) => files::fetch_code(&self.ctx, command.lease_epoch, code)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    /// The repository of `dir`, which [`Self::workspace`] returned.
    pub(super) async fn place(&self, command: &StartJob, dir: &std::path::Path) -> Place {
        if matches!(command.workspace, WorkspaceSpec::GitWorktree { .. }) {
            // Just made, or checked since an agent worked there.
            return Place::worktree(dir);
        }
        let made = qarig_platform::paths::resolve(dir)
            .ok()
            .and_then(|dir| worktree::containing(&self.ctx.store, &dir).ok());
        match made {
            Some(None) => Place::owners(dir),
            // An earlier agent may have led its `.git` file elsewhere.
            Some(Some(row)) if cleanup::is_own(&self.ctx, &row).await => Place::worktree(&row.path),
            _ => Place::unknown(dir),
        }
    }

    /// The attempt's working directory, and the commit checked out for it if it gets a
    /// worktree of its own.
    async fn workspace(&self, command: &StartJob) -> Result<(PathBuf, Option<String>), Rejection> {
        let config = &self.ctx.config;
        let trees = &self.ctx.worktrees;
        // From here on cleaning up knows that the attempt works there.
        let note_dir = |dir: &std::path::Path| {
            if let Some(attempt) = self.attempts().get_mut(&command.lease_epoch.get()) {
                attempt.working_dir = Some(dir.to_path_buf());
            }
        };
        if let (WorkspaceSpec::GitWorktree { .. }, Some(from)) =
            (&command.workspace, &command.continues)
        {
            return self.earlier_worktree(command, from, note_dir).await;
        }
        if let WorkspaceSpec::GitWorktree { repo, git_ref } = &command.workspace {
            // Not minutes of fetching for a job whose device is in use.
            let held = self.held_resources(Some(command.lease_epoch));
            policy::check_resources(config, self.screen_locked(), &command.resources, &held)
                .await?;
            let code = self.code(command).await?;
            let version = Version::new(git_ref.as_deref(), code.as_ref());
            let created = worktree::create(&self.ctx, command, repo, version, note_dir).await?;
            return Ok((created.path, Some(created.commit)));
        }
        let unreadable = |e: crate::db::DbError| {
            Rejection::new(
                RejectReason::Capacity,
                format!("the recorded worktrees cannot be read: {e}"),
            )
        };
        // A directory in an earlier job's worktree: not while it is being removed, and only
        // when that job really got it.
        let recorded = match &command.workspace {
            WorkspaceSpec::Directory { path } => {
                match qarig_platform::paths::resolve(std::path::Path::new(path)) {
                    Ok(dir) => worktree::containing(&self.ctx.store, &dir).map_err(unreadable)?,
                    Err(_) => None,
                }
            }
            _ => None,
        };
        let _using = match &recorded {
            Some(found) => Some(trees.dirs.lock(&found.path).await),
            None => None,
        };
        if let Some(found) = &recorded {
            let now = worktree::of_epoch(&self.ctx.store, found.epoch).map_err(unreadable)?;
            if !now.is_some_and(|now| now.used && now.state == worktree::State::Ready) {
                return Err(Rejection::new(
                    RejectReason::WorkspaceUnavailable,
                    format!(
                        "worktree `{}` was removed or is about to be",
                        found.path.display()
                    ),
                ));
            }
        }
        let dir = policy::resolve_workspace(
            config,
            &self.ctx.data_dir,
            &trees.root,
            &command.workspace,
            recorded.is_some(),
        )?;
        note_dir(&dir);
        Ok((dir, None))
    }

    /// For a job that goes on from an earlier one: checks that this node ran that and that
    /// nothing of it runs any more (the hub may have given it up while the node was away), and
    /// returns its session unless a new one is to be started.
    fn earlier_session(&self, command: &StartJob) -> Result<Option<Fork>, Rejection> {
        let Some(from) = &command.continues else {
            return Ok(None);
        };
        let lasting = |detail: String| Rejection::new(RejectReason::WorkspaceUnavailable, detail);
        let later = |detail: String| Rejection::new(RejectReason::Capacity, detail);
        let row = self
            .ctx
            .store
            .launch(from.lease_epoch)
            .map_err(|e| later(format!("the launch records cannot be read: {e}")))?
            .filter(|row| {
                row.job == from.job.get()
                    && row.attempt == from.attempt.get()
                    && row.job_key.zip(from.job_key).is_none_or(|(a, b)| a == b)
            })
            .ok_or_else(|| {
                lasting(format!(
                    "this node has no record of job {}: dispatch a new job",
                    from.job
                ))
            })?;
        if self.is_active(from.lease_epoch) || !matches!(row.state.as_str(), "ended" | "lost") {
            return Err(later(format!(
                "job {} has not ended on this node",
                from.job
            )));
        }
        if self.may_run(&row) {
            return Err(later(format!(
                "processes of job {} may still run on this node",
                from.job
            )));
        }
        if from.new_session {
            return Ok(None);
        }
        let dir = JobDir::for_attempt(&self.ctx.data_dir, from.job, from.attempt, from.lease_epoch);
        let session: Option<SessionRef> = std::fs::read(dir.session_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let (Some(mut session), Some(id)) = (session, row.session_id) else {
            return Err(lasting(format!(
                "the agent session of job {} is not recorded here any more: continue with a new session",
                from.job
            )));
        };
        if session.runtime != command.agent.definition.runtime {
            return Err(lasting(
                "the session is another runtime's: continue with a new session".to_owned(),
            ));
        }
        session.session_id = SessionId::new(id);
        Ok(Some(Fork {
            session,
            usage: from.usage,
        }))
    }

    /// What the node recorded of an attempt's processes.
    pub(super) fn recorded(&self, row: &LaunchRow) -> RecordedLaunch {
        RecordedLaunch {
            root: row
                .pid
                .filter(|pid| *pid != 0)
                .zip(row.process_start_time)
                .map(|(pid, start_time)| qarig_platform::ProcessIdentity { pid, start_time }),
            boot_id: row.boot_id.clone(),
            marker: self.ctx.store.marker(LeaseEpoch::new(row.lease_epoch)),
        }
    }

    /// Whether processes of a recorded attempt may still run.
    pub(super) fn may_run(&self, row: &LaunchRow) -> bool {
        let boot = self.ctx.store.boot_id().as_str().to_owned();
        !matches!(
            qarig_platform::recorded_tree_alive(&self.recorded(row), &boot),
            Ok(false)
        )
    }

    /// The job of an ended attempt in `dir` whose processes the node could not end, if some of
    /// them still run.
    fn left_running(&self, dir: &std::path::Path) -> Result<Option<JobId>, crate::db::DbError> {
        let left: Vec<(i64, String)> = self.ctx.store.with_conn(|conn| {
            conn.prepare(
                "SELECT lease_epoch, working_dir FROM launches
                  WHERE working_dir IS NOT NULL AND ended_at_ms IS NOT NULL AND tree_gone = 0",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
        })?;
        for (epoch, used) in left {
            if !qarig_platform::paths::overlaps(std::path::Path::new(&used), dir) {
                continue;
            }
            let epoch = LeaseEpoch::new(u64::try_from(epoch).unwrap_or_default());
            if let Some(row) = self
                .ctx
                .store
                .launch(epoch)?
                .filter(|row| self.may_run(row))
            {
                return Ok(Some(JobId::new(row.job)));
            }
        }
        Ok(None)
    }

    /// The worktree of the earlier job, with the commit asked for checked out.
    async fn earlier_worktree(
        &self,
        command: &StartJob,
        from: &ContinueFrom,
        note_dir: impl Fn(&std::path::Path),
    ) -> Result<(PathBuf, Option<String>), Rejection> {
        let lasting = |detail: String| Rejection::new(RejectReason::WorkspaceUnavailable, detail);
        let later = |detail: String| Rejection::new(RejectReason::Capacity, detail);
        let unreadable =
            |e: crate::db::DbError| later(format!("the recorded worktrees cannot be read: {e}"));
        let removed = || {
            lasting(format!(
                "the worktree of job {} was removed: dispatch a new job",
                from.job
            ))
        };
        let dir: PathBuf = self
            .ctx
            .store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT working_dir FROM launches WHERE lease_epoch = ?1",
                    [epoch_i64(from.lease_epoch)],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .map_err(unreadable)?
            .map(PathBuf::from)
            .ok_or_else(removed)?;
        let resolved = qarig_platform::paths::resolve(&dir)
            .map_err(|e| later(format!("`{}`: {e}", dir.display())))?;
        let found = worktree::containing(&self.ctx.store, &resolved)
            .map_err(unreadable)?
            .ok_or_else(removed)?;
        let using = self.ctx.worktrees.dirs.lock(&found.path).await;
        let now = worktree::of_epoch(&self.ctx.store, found.epoch).map_err(unreadable)?;
        if !worktree::root_is_there(&found.path) {
            return Err(later(
                "the worktree root is not there: its disk may not be mounted".to_owned(),
            ));
        }
        if !now.is_some_and(|now| now.used && now.state == worktree::State::Ready) || !dir.is_dir()
        {
            return Err(removed());
        }
        if self.uses(&dir) {
            return Err(later(format!(
                "another job works in the worktree of job {}",
                from.job
            )));
        }
        if let Some(job) = self.left_running(&dir).map_err(unreadable)? {
            return Err(later(format!(
                "processes of job {job} may still run in the worktree"
            )));
        }
        note_dir(&dir);
        let code = self.code(command).await?;
        let version = Version::new(from.git_ref.as_deref(), code.as_ref());
        let commit = worktree::switch(&self.ctx, command, &found, using, version).await?;
        Ok((dir, Some(commit)))
    }

    /// Commits `launching` with `job_accepted`, unless a stop arrived first. Returns
    /// whether the attempt was accepted.
    pub(super) async fn accept(&self, command: &StartJob, prepared: &Prepared) -> bool {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        self.ctx.events.flush().await;
        let resources = serde_json::to_string(&command.resources).unwrap_or_else(|_| "[]".into());
        let working_dir = prepared.spec.working_dir.to_string_lossy().into_owned();
        let runtime = command.agent.definition.runtime.to_string();
        let marker = prepared.spec.marker.value().to_owned();
        // The phase is decided under the attempts lock; the commit runs outside it, so
        // heartbeats and stop_job never wait for the database. A stop that arrives in
        // between is seen by the run like any later stop.
        let launching = {
            let mut attempts = self.attempts();
            let Some(attempt) = attempts.get_mut(&ids.epoch.get()) else {
                return false;
            };
            if attempt.stop_requested() {
                false
            } else {
                attempt.phase = AttemptPhase::Launching;
                true
            }
        };
        let result = if !launching {
            None
        } else {
            {
                let event = KnownEvent::JobAccepted(JobAccepted {
                    job: ids.job,
                    attempt: ids.attempt,
                    lease_epoch: ids.epoch,
                });
                Some(self.ctx.store.commit(vec![event.into()], |tx, _| {
                    tx.execute(
                        "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state,
                                               resources_json, working_dir, boot_id, marker,
                                               timeout_s, accepted_at_ms, job_key)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'launching', ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                        params![
                            epoch_i64(ids.epoch),
                            i64::try_from(ids.job.get()).unwrap_or(i64::MAX),
                            ids.attempt.get(),
                            command.task.as_str(),
                            runtime,
                            resources,
                            working_dir,
                            self.ctx.store.boot_id().as_str(),
                            marker,
                            command
                                .timeout_s
                                .filter(|t| *t > 0)
                                .map(|t| i64::try_from(t).unwrap_or(i64::MAX)),
                            now_ms(),
                            command.job_key.map(|key| key.to_hex())
                        ],
                    )
                }))
            }
        };
        match result {
            Some(Ok(_)) => true,
            None => {
                self.end_unaccepted(command).await;
                false
            }
            Some(Err(e)) => {
                tracing::error!(error = %e, "cannot commit launching");
                let rejection = Rejection::new(
                    RejectReason::Capacity,
                    format!("the node could not record the launch: {e}"),
                );
                self.reject(ids, &rejection).await;
                self.attempts().remove(&ids.epoch.get());
                false
            }
        }
    }

    /// Ends an attempt stopped while it was being prepared: `stopped`, never started.
    pub(super) async fn end_unaccepted(&self, command: &StartJob) {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let marker = self.ctx.store.marker(command.lease_epoch);
        let row = UnacceptedRow {
            task: command.task.as_str().to_owned(),
            runtime: command.agent.definition.runtime.to_string(),
            marker: marker.value().to_owned(),
            job_key: command.job_key,
            stop_reason: self
                .attempts()
                .get(&ids.epoch.get())
                .and_then(|a| *a.stop.borrow())
                .and_then(|s| wire_name(&s.reason)),
        };
        let end = End::not_started(Outcome::Stopped, true, None);
        self.commit_finished(ids, end, Some(row), "ended").await;
    }
}
