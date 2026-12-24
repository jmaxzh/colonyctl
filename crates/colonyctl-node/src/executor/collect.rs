//! `collect`: uploading an ended attempt's files and reporting them, with the usage read
//! from its transcripts.

use super::*;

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
    /// attempts the node does not know and for another epoch.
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
        let epoch = command.lease_epoch.get();
        if !self
            .collecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(epoch)
        {
            return;
        }
        self.collect_items(command).await;
        self.collecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&epoch);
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
            match item {
                CollectItem::RawOutput => {
                    let name = ArtifactName::new(JobDir::RAW_ARCHIVE_FILE_NAME);
                    self.upload_artifact(
                        ids,
                        &dir.raw_archive(),
                        ArtifactKind::RawOutput,
                        name,
                        Some("application/x-ndjson".to_owned()),
                    )
                    .await;
                }
                CollectItem::Transcript => self.collect_transcripts(ids, &dir).await,
                CollectItem::Otel => self.collect_telemetry(ids, &dir).await,
                // An item of a later version: the others are still uploaded.
                _ => tracing::debug!(job = %ids.job, ?item, "unknown collect item skipped"),
            }
        }
    }

    /// Uploads the files the runtime returns for the attempt's session, as masked copies,
    /// and sends the usage the runtime reads from them ([`Runtime::transcript_usage`]):
    /// the `usage` events, then one `usage_summary` per source, then the `artifact`
    /// events. The summaries go before the artifacts because the hub asks for a
    /// transcript again, on every new connection, until its artifact arrived: should the
    /// node stop in between, the usage is read and sent again (the hub deduplicates it).
    async fn collect_transcripts(&self, ids: AttemptIds, dir: &JobDir) {
        let session: Option<SessionRef> = std::fs::read(dir.session_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(session) = session else {
            let notice = self.notice(
                NoticeLevel::Info,
                "no_transcript",
                "the attempt has no recorded session",
                Some(ids),
            );
            self.ctx.events.push(notice).await;
            return;
        };
        let runtime = self.ctx.runtimes.get(&session.runtime);
        let artifacts = match &runtime {
            Some(runtime) => runtime.collect(&session).await,
            None => Err(RuntimeError::UnknownRuntime(session.runtime.clone())),
        };
        let artifacts = match artifacts {
            Ok(artifacts) => artifacts,
            Err(e) => {
                let notice = self.notice(
                    NoticeLevel::Info,
                    "collect_unsupported",
                    &format!("transcripts cannot be collected: {e}"),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
                return;
            }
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
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "collect_failed",
                        &format!("cannot read `{}`: {e}", artifact.name.as_str()),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
                    continue;
                }
            };
            let blob = match self
                .upload_blob(ids, &copy, artifact.kind, &artifact.name)
                .await
            {
                // The node is shutting down: the hub asks again on the next connection.
                Upload::Abandoned => return,
                Upload::Failed => None,
                Upload::Done(sha256, size) => Some((sha256, size)),
            };
            // Read also when the hub refused the file: the usage stands on its own.
            if let Some(read) = runtime
                .as_ref()
                .and_then(|runtime| runtime.transcript_usage(&session, &artifact, &masked))
            {
                if read.unreadable > 0 {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "transcript_unreadable",
                        &format!(
                            "{} line(s) of `{}` could not be read for usage; the first: {}",
                            read.unreadable,
                            artifact.name.as_str(),
                            read.problem.as_deref().unwrap_or("unknown")
                        ),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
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
    /// for a week until an artifact arrives.
    async fn collect_telemetry(&self, ids: AttemptIds, dir: &JobDir) {
        if let Some(receiver) = &self.ctx.telemetry {
            receiver.wait_closed(ids.epoch).await;
        }
        let archive = dir.telemetry_dir().join(otlp::ARCHIVE_FILE_NAME);
        let bytes = match std::fs::read(&archive) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return;
            }
            Err(e) => {
                let notice = self.notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
                return;
            }
        };
        let copy = dir.artifacts_dir().join(otlp::ARCHIVE_FILE_NAME);
        if let Err(e) = std::fs::write(&copy, self.ctx.redactor().redact(&bytes)) {
            let notice = self.notice(
                NoticeLevel::Warning,
                "collect_failed",
                &format!("cannot copy `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                Some(ids),
            );
            self.ctx.events.push(notice).await;
            return;
        }
        self.upload_artifact(
            ids,
            &copy,
            ArtifactKind::Otel,
            ArtifactName::new(otlp::ARCHIVE_FILE_NAME),
            Some(otlp::ARCHIVE_MEDIA_TYPE.to_owned()),
        )
        .await;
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
    ) {
        if let Upload::Done(sha256, size) = self.upload_blob(ids, path, kind, &name).await {
            self.report_artifact(ids, kind, name, media_type, sha256, size)
                .await;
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
                let notice = self.notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", name.as_str()),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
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
        loop {
            connections.borrow_and_update();
            match self.ctx.blobs.upload(path, &sha256, size, owner).await {
                Ok(()) => return Upload::Done(sha256, size),
                Err(e) if e.is_retryable() => {
                    tracing::info!(error = %e, "upload deferred to the next connection");
                    if connections.changed().await.is_err() {
                        return Upload::Abandoned;
                    }
                }
                Err(e) => {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "upload_failed",
                        &format!("uploading `{}` failed: {e}", name.as_str()),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
                    return Upload::Failed;
                }
            }
        }
    }

    /// Reports an uploaded file with an `artifact` event; for the raw archive, also
    /// records its size and digest.
    async fn report_artifact(
        &self,
        ids: AttemptIds,
        kind: ArtifactKind,
        name: ArtifactName,
        media_type: Option<String>,
        sha256: Sha256Digest,
        size: u64,
    ) {
        if kind == ArtifactKind::RawOutput {
            let _ = self.ctx.store.with_conn(|conn| {
                conn.execute(
                    "UPDATE job_dirs SET raw_archive_bytes = ?1, raw_archive_sha256 = ?2
                      WHERE lease_epoch = ?3",
                    params![
                        i64::try_from(size).unwrap_or(i64::MAX),
                        sha256.to_hex(),
                        epoch_i64(ids.epoch)
                    ],
                )
            });
        }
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
