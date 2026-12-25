//! `collect`: uploading an ended attempt's files and reporting them, with the usage read
//! from its transcripts.

use super::*;

/// How long after a failed upload it is tried again, unless the node connects again before:
/// doubled every time, up to [`MAX_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(5 * 60);

/// What is known of an attempt's files of one kind (`job_dirs.*_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileState {
    /// The hub does not have them, or not all of them.
    Pending,
    /// The hub has them.
    Uploaded,
    /// The attempt left none.
    Nothing,
}

/// How an upload through the blob endpoint ended.
enum Upload {
    /// The hub has the file: its digest and size.
    Done(Sha256Digest, u64),
    /// The file could not be read, or the hub refused it; a notice says why.
    Failed,
    /// The node is shutting down before the file was uploaded.
    Abandoned,
}

impl Executor {
    /// Handles `collect`: uploads the attempt's files once it has ended. Ignored for
    /// attempts the node does not know, for another epoch, and once the job directory was
    /// removed.
    pub async fn collect(self: &Arc<Self>, command: Collect) {
        {
            let mut attempts = self.attempts();
            if let Some(attempt) = attempts.get_mut(&command.lease_epoch.get()) {
                if attempt.ids.job != command.job || attempt.ids.attempt != command.attempt {
                    return;
                }
                if attempt.is_active() {
                    attempt.pending_collect.push(command);
                    return;
                }
            }
        }
        match self.ctx.store.launch(command.lease_epoch) {
            Ok(Some(row))
                if row.job == command.job.get() && row.attempt == command.attempt.get() => {}
            _ => return,
        }
        let this = Arc::clone(self);
        self.spawn(async move { this.collect_now(command).await });
    }

    pub(super) async fn collect_now(&self, command: Collect) {
        let Some(mut collecting) = self.begin_collect(command.lease_epoch, &command.items) else {
            return;
        };
        // Looked up now that cleaning up cannot remove it any more. An error reading it is
        // no reason not to try.
        let removed: Result<bool, _> = self.ctx.store.with_conn(|conn| {
            conn.query_row(
                "SELECT count(*) > 0 FROM job_dirs
                  WHERE lease_epoch = ?1 AND removed_at_ms IS NOT NULL",
                [epoch_i64(command.lease_epoch)],
                |row| row.get(0),
            )
        });
        if matches!(removed, Ok(true)) {
            tracing::debug!(job = %command.job, "files asked for of a job directory that was removed");
            return;
        }
        let mut items = command.items.clone();
        while !items.is_empty() {
            let command = Collect {
                items,
                ..command.clone()
            };
            self.collect_items(command).await;
            items = collecting.asked_meanwhile();
        }
    }

    /// Records what became of an attempt's files of one kind. What the hub once had stays
    /// uploaded.
    pub(super) fn note_files(&self, ids: AttemptIds, item: CollectItem, state: FileState) {
        let column = match item {
            CollectItem::RawOutput => "raw_output_state",
            CollectItem::Transcript => "transcript_state",
            CollectItem::Otel => "otel_state",
            CollectItem::Files => "evidence_state",
            _ => return,
        };
        let state = match state {
            FileState::Pending => return,
            FileState::Uploaded => "uploaded",
            FileState::Nothing => "nothing",
        };
        // A file may have been reported since the upload looked for them.
        let more = if item == CollectItem::Files {
            " AND NOT EXISTS (SELECT 1 FROM evidence WHERE lease_epoch = ?2 AND uploaded = 0)"
        } else {
            ""
        };
        let noted = self.ctx.store.with_conn(|conn| {
            conn.execute(
                &format!(
                    "UPDATE job_dirs SET {column} = ?1
                      WHERE lease_epoch = ?2 AND {column} <> 'uploaded'{more}"
                ),
                params![state, epoch_i64(ids.epoch)],
            )
        });
        if let Err(e) = noted {
            tracing::error!(error = %e, "cannot record that files were uploaded");
        }
    }

    /// Sends a notice about collecting an attempt's files, once per run of the node: the
    /// hub asks every hour for files that have not arrived.
    async fn collect_notice(&self, level: NoticeLevel, code: &str, message: &str, ids: AttemptIds) {
        let new = self
            .noticed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((ids.epoch.get(), format!("{code}: {message}")));
        if new {
            let notice = self.notice(level, code, message, Some(ids));
            self.ctx.events.push(notice).await;
        }
    }

    async fn collect_items(&self, command: Collect) {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let dir = JobDir::for_attempt(&self.ctx.data_dir, ids.job, ids.attempt, ids.epoch);
        // `otel` last: it waits until the attempt's telemetry endpoint is closed, which
        // must not hold back the other items.
        let mut items = command.items;
        items.sort_by_key(|item| *item == CollectItem::Otel);
        for item in items {
            let state = match item {
                CollectItem::RawOutput => {
                    let name = ArtifactName::new(JobDir::RAW_ARCHIVE_FILE_NAME);
                    self.upload_artifact(
                        ids,
                        &dir.raw_archive(),
                        ArtifactKind::RawOutput,
                        name,
                        Some("application/x-ndjson".to_owned()),
                    )
                    .await
                }
                CollectItem::Transcript => self.collect_transcripts(ids, &dir).await,
                CollectItem::Otel => self.collect_telemetry(ids, &dir).await,
                CollectItem::Files => self.upload_evidence(ids, &dir, true).await,
                // An item of a later version: the others are still uploaded.
                _ => {
                    tracing::debug!(job = %ids.job, ?item, "unknown collect item skipped");
                    continue;
                }
            };
            self.note_files(ids, item, state);
        }
    }

    /// Uploads the evidence of an attempt that the hub does not have, also while the attempt
    /// runs, and reports each file with an `artifact` event. One at a time: `collect` can ask
    /// for them while the attempt's own upload is still going on. `again` sends those too that
    /// were uploaded before: the hub, which asks for them, may have lost them or never got the
    /// event.
    pub(super) async fn upload_evidence(
        &self,
        ids: AttemptIds,
        dir: &JobDir,
        again: bool,
    ) -> FileState {
        let _alone = self.uploading_evidence.lock().await;
        type Row = (String, String, Option<String>);
        let rows = self.ctx.store.with_conn(|conn| {
            conn.prepare(
                "SELECT sha256, name, media_type FROM evidence
                  WHERE lease_epoch = ?1 AND (uploaded = 0 OR ?2) ORDER BY name, sha256",
            )?
            .query_map(params![epoch_i64(ids.epoch), again], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<Row>, _>>()
        });
        let rows = match rows {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the recorded evidence");
                return FileState::Pending;
            }
        };
        let mut state = FileState::Uploaded;
        for (sha256, name, media_type) in rows {
            let copy = dir
                .path()
                .join(crate::report::EVIDENCE_DIR_NAME)
                .join(&sha256);
            let uploaded = self
                .upload_artifact(
                    ids,
                    &copy,
                    ArtifactKind::File,
                    ArtifactName::new(name.clone()),
                    media_type,
                )
                .await;
            if uploaded != FileState::Uploaded {
                state = FileState::Pending;
                continue;
            }
            let noted = self.ctx.store.with_conn(|conn| {
                conn.execute(
                    "UPDATE evidence SET uploaded = 1
                      WHERE lease_epoch = ?1 AND sha256 = ?2 AND name = ?3",
                    params![epoch_i64(ids.epoch), sha256, name],
                )
            });
            if let Err(e) = noted {
                tracing::error!(error = %e, "cannot record that evidence was uploaded");
            }
        }
        let any: Result<bool, _> = self.ctx.store.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM evidence WHERE lease_epoch = ?1)",
                [epoch_i64(ids.epoch)],
                |row| row.get(0),
            )
        });
        if matches!(any, Ok(false)) {
            return FileState::Nothing;
        }
        state
    }

    /// Uploads the files the runtime returns for the attempt's session, as masked copies,
    /// and sends the usage the runtime reads from them ([`Runtime::transcript_usage`]):
    /// the `usage` events, then one `usage_summary` per source, then the `artifact`
    /// events. The summaries go before the artifacts because the hub asks for a
    /// transcript again, on every new connection, until its artifact arrived: should the
    /// node stop in between, the usage is read and sent again (the hub deduplicates it).
    async fn collect_transcripts(&self, ids: AttemptIds, dir: &JobDir) -> FileState {
        let session: Option<SessionRef> = std::fs::read(dir.session_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        // A copied session got its id after the file was written.
        let own = self.ctx.store.launch(ids.epoch).ok().flatten();
        // One that never got any has no transcript: the file names the session it copies.
        let session = session.and_then(|session| match own {
            Some(row) => Some(SessionRef {
                session_id: SessionId::new(row.session_id?),
                ..session
            }),
            None => Some(session),
        });
        let Some(session) = session else {
            self.collect_notice(
                NoticeLevel::Info,
                "no_transcript",
                "the attempt has no recorded session",
                ids,
            )
            .await;
            return FileState::Nothing;
        };
        let runtime = self.ctx.runtimes.get(&session.runtime);
        let artifacts = match &runtime {
            Some(runtime) => runtime.collect(&session).await,
            None => Err(RuntimeError::UnknownRuntime(session.runtime.clone())),
        };
        let artifacts = match artifacts {
            Ok(artifacts) => artifacts,
            Err(e) => {
                self.collect_notice(
                    NoticeLevel::Info,
                    "collect_unsupported",
                    &format!("transcripts cannot be collected: {e}"),
                    ids,
                )
                .await;
                return FileState::Pending;
            }
        };
        let mut state = if artifacts.is_empty() {
            FileState::Nothing
        } else {
            FileState::Uploaded
        };
        let mut uploaded = Vec::new();
        let mut usage: Vec<TranscriptUsage> = Vec::new();
        for artifact in artifacts {
            // Masked copy in the job directory; the upload is of the copy.
            let copy = dir.artifacts_dir().join(artifact.name.as_str());
            let masked = std::fs::read(&artifact.path)
                .map(|bytes| self.ctx.redactor().redact(&bytes).into_owned())
                .and_then(|bytes| std::fs::write(&copy, &bytes).map(|()| bytes));
            let masked = match masked {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.collect_notice(
                        NoticeLevel::Warning,
                        "collect_failed",
                        &format!("cannot read `{}`: {e}", artifact.name.as_str()),
                        ids,
                    )
                    .await;
                    state = FileState::Pending;
                    continue;
                }
            };
            let blob = match self
                .upload_blob(ids, &copy, artifact.kind, &artifact.name)
                .await
            {
                // The node is shutting down: the hub asks again on the next connection.
                Upload::Abandoned => return FileState::Pending,
                Upload::Failed => {
                    state = FileState::Pending;
                    None
                }
                Upload::Done(sha256, size) => Some((sha256, size)),
            };
            // Read also when the hub refused the file: the usage stands on its own.
            if let Some(read) = runtime
                .as_ref()
                .and_then(|runtime| runtime.transcript_usage(&session, &artifact, &masked))
            {
                if read.unreadable > 0 {
                    self.collect_notice(
                        NoticeLevel::Warning,
                        "transcript_unreadable",
                        &format!(
                            "{} line(s) of `{}` could not be read for usage; the first: {}",
                            read.unreadable,
                            artifact.name.as_str(),
                            read.problem.as_deref().unwrap_or("unknown")
                        ),
                        ids,
                    )
                    .await;
                }
                match usage.iter_mut().find(|u| u.source == read.source) {
                    Some(same) => same.records.extend(read.records),
                    None => usage.push(read),
                }
            }
            if let Some((sha256, size)) = blob {
                uploaded.push((artifact, sha256, size));
            }
        }
        for read in usage {
            self.send_transcript_usage(ids, read).await;
        }
        for (artifact, sha256, size) in uploaded {
            self.report_artifact(
                ids,
                artifact.kind,
                artifact.name,
                artifact.media_type,
                sha256,
                size,
            )
            .await;
        }
        state
    }

    /// Sends the usage read from an attempt's transcripts: one `usage` event per record
    /// (a request id once), then `usage_summary` with how many were sent and how many
    /// the outbox had to drop meanwhile.
    async fn send_transcript_usage(&self, ids: AttemptIds, read: TranscriptUsage) {
        let mut seen = HashSet::new();
        let mut sent = 0u64;
        for mut record in read.records {
            if !seen.insert(record.request_id.clone()) {
                continue;
            }
            record.raw_usage_json = limit_raw_usage(record.raw_usage_json, self.ctx.redactor());
            let event = KnownEvent::Usage(UsageEvent {
                job: ids.job,
                attempt: ids.attempt,
                lease_epoch: ids.epoch,
                record,
            });
            self.ctx.events.push(event.into()).await;
            sent += 1;
        }
        let dropped = self.ctx.store.take_dropped_usage(ids.epoch, read.source);
        let summary = KnownEvent::UsageSummary(UsageSummaryEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            source: read.source,
            records: sent.saturating_sub(dropped),
            dropped,
        });
        self.ctx.events.push(summary.into()).await;
    }

    /// Uploads the attempt's telemetry archive once its endpoint is closed, as a masked
    /// copy (secrets registered since the requests arrived are masked too). Nothing when
    /// the agent sent nothing; not a notice, since the hub asks again on every connection
    /// and every hour for two weeks until an artifact arrives.
    async fn collect_telemetry(&self, ids: AttemptIds, dir: &JobDir) -> FileState {
        if let Some(receiver) = &self.ctx.telemetry {
            receiver.wait_closed(ids.epoch).await;
        }
        let archive = dir.telemetry_dir().join(otlp::ARCHIVE_FILE_NAME);
        let bytes = match std::fs::read(&archive) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return FileState::Nothing;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return FileState::Nothing;
            }
            Err(e) => {
                self.collect_notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                    ids,
                )
                .await;
                return FileState::Pending;
            }
        };
        let copy = dir.artifacts_dir().join(otlp::ARCHIVE_FILE_NAME);
        if let Err(e) = std::fs::write(&copy, self.ctx.redactor().redact(&bytes)) {
            self.collect_notice(
                NoticeLevel::Warning,
                "collect_failed",
                &format!("cannot copy `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                ids,
            )
            .await;
            return FileState::Pending;
        }
        self.upload_artifact(
            ids,
            &copy,
            ArtifactKind::Otel,
            ArtifactName::new(otlp::ARCHIVE_FILE_NAME),
            Some(otlp::ARCHIVE_MEDIA_TYPE.to_owned()),
        )
        .await
    }

    /// Uploads a file through the blob endpoint and reports it with an `artifact` event
    /// ([`Executor::upload_blob`], [`Executor::report_artifact`]).
    async fn upload_artifact(
        &self,
        ids: AttemptIds,
        path: &std::path::Path,
        kind: ArtifactKind,
        name: ArtifactName,
        media_type: Option<String>,
    ) -> FileState {
        match self.upload_blob(ids, path, kind, &name).await {
            Upload::Done(sha256, size) => {
                self.report_artifact(ids, kind, name, media_type, sha256, size)
                    .await;
                FileState::Uploaded
            }
            // The hub asks again.
            Upload::Failed | Upload::Abandoned if path.exists() => FileState::Pending,
            Upload::Failed | Upload::Abandoned => FileState::Nothing,
        }
    }

    /// Uploads a file through the blob endpoint, resuming and retrying on every new
    /// connection until it succeeds or the hub refuses it (a notice says so).
    async fn upload_blob(
        &self,
        ids: AttemptIds,
        path: &std::path::Path,
        kind: ArtifactKind,
        name: &ArtifactName,
    ) -> Upload {
        let (sha256, size) = match digest_file(path).await {
            Ok(digest) => digest,
            Err(e) => {
                self.collect_notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", name.as_str()),
                    ids,
                )
                .await;
                return Upload::Failed;
            }
        };
        let owner = UploadOwner {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            kind,
        };
        let mut connections = self.ctx.blobs.connections();
        let mut delay = FIRST_RETRY;
        loop {
            connections.borrow_and_update();
            match self.ctx.blobs.upload(path, &sha256, size, owner).await {
                Ok(()) => return Upload::Done(sha256, size),
                Err(e) if e.is_retryable() => {
                    tracing::info!(error = %e, "the upload is tried again later");
                    // The request may fail while the connection to the hub stays up.
                    tokio::select! {
                        changed = connections.changed() => if changed.is_err() {
                            return Upload::Abandoned;
                        },
                        () = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(MAX_RETRY);
                }
                Err(e) => {
                    self.collect_notice(
                        NoticeLevel::Warning,
                        "upload_failed",
                        &format!("uploading `{}` failed: {e}", name.as_str()),
                        ids,
                    )
                    .await;
                    return Upload::Failed;
                }
            }
        }
    }

    /// Reports an uploaded file with an `artifact` event.
    async fn report_artifact(
        &self,
        ids: AttemptIds,
        kind: ArtifactKind,
        name: ArtifactName,
        media_type: Option<String>,
        sha256: Sha256Digest,
        size: u64,
    ) {
        let event = KnownEvent::Artifact(ArtifactEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            artifact_kind: kind,
            name,
            blob: BlobRef {
                sha256,
                size,
                media_type,
            },
        });
        self.ctx.events.push(event.into()).await;
    }
}
