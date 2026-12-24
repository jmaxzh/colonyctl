//! Preparing an attempt and accepting it: the admission checks, everything that has to be
//! ready before the agent may start, and the commit of `launching` with `job_accepted`.

use super::*;

/// What preparing an attempt produced.
pub(super) struct Prepared {
    pub(super) runtime: Arc<dyn Runtime>,
    pub(super) spec: JobSpec,
    pub(super) dir: JobDir,
    pub(super) plan: LaunchPlan,
    /// The commit checked out for a `git_worktree` workspace.
    pub(super) commit: Option<String>,
    /// The attempt's telemetry endpoint; dropping it closes the endpoint.
    pub(super) telemetry: Option<Registration>,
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

impl Executor {
    /// Capacity and disk checks before preparing.
    pub(super) fn admission(&self) -> Option<Rejection> {
        let active = self.attempts().values().filter(|a| a.is_active()).count();
        let max = usize::try_from(self.ctx.config.node.max_parallel).unwrap_or(usize::MAX);
        if active >= max {
            return Some(Rejection::new(
                RejectReason::Capacity,
                format!("this node runs {active} of {max} attempts already"),
            ));
        }
        let min_free = self.ctx.config.node.min_free_disk_bytes;
        if min_free > 0
            && colonyctl_platform::free_disk_bytes(&self.ctx.data_dir)
                .is_ok_and(|free| free < min_free)
        {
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
        policy::check_definition(config, &command.agent)?;
        let runtime_id = &command.agent.definition.runtime;
        let runtime = self.ctx.runtimes.get(runtime_id).ok_or_else(|| {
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
        let (working_dir, commit) = self.workspace(command).await?;
        let held = self.held_resources(Some(command.lease_epoch));
        policy::take_resources(config, &command.resources, &held).await?;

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
        let marker = AttemptMarker::new(
            &self.ctx.store.instance_id().to_string(),
            command.lease_epoch.get(),
        );
        let telemetry = self.ctx.telemetry.as_ref().map(|receiver| {
            let owner = otlp::Owner {
                job: command.job,
                attempt: command.attempt,
                epoch: command.lease_epoch,
            };
            receiver.register(owner, &dir, runtime.telemetry())
        });
        let endpoint = telemetry.as_ref().map(Registration::endpoint);
        let spec = JobSpec::from_start_job(command, working_dir, endpoint, marker);
        let plan = runtime
            .prepare(&spec, &dir)
            .await
            .map_err(|e| runtime_rejection(&e))?;
        dir.write_plan(&plan).map_err(|e| runtime_rejection(&e))?;
        let secrets_path = self.ctx.data_dir.join(SECRETS_FILE_NAME);
        let secrets = FileSecrets::load(&secrets_path)
            .map_err(|e| Rejection::new(RejectReason::InvalidRequest, e.to_string()))?;
        for name in secrets.names() {
            if let Some(value) = colonyctl_runtimes::SecretSource::secret(&secrets, name) {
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
            telemetry,
        })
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
        if let WorkspaceSpec::GitWorktree { repo, git_ref } = &command.workspace {
            // Not minutes of fetching for a job whose device is in use.
            let held = self.held_resources(Some(command.lease_epoch));
            policy::check_resources(config, &command.resources, &held).await?;
            let created =
                worktree::create(&self.ctx, command, repo, git_ref.as_deref(), note_dir).await?;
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
                match colonyctl_platform::paths::resolve(std::path::Path::new(path)) {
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
                let event = self.rejected(ids, &rejection);
                self.commit_now(vec![event]).await;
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
        let marker = AttemptMarker::new(
            &self.ctx.store.instance_id().to_string(),
            command.lease_epoch.get(),
        );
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
