//! Exclusive, exact-intent orchestration of already prepared migration journals.
//! Publication completion is deliberately distinct from independent recovery and cutover.
use crate::{
    RemoteConfig, RemoteCredentials, RepositorySession, Result, SdkError, SdkErrorCode, e2ee,
};
use e2ee::{
    EncryptionError, FileInitializationJournal, FileMigrationEnrollmentJournal,
    FileMigrationProgressJournal, InitialConfigPublicationOutcome, InitializationJournal,
    InitializationRecord, InitializationStage, MigrationProgressLease, SecretSession,
    SessionBinding,
};
use graft::{
    remote::Remote,
    repo::{
        BranchConfig, MigrationDependencyVerification, MigrationPublicationBudget,
        MigrationSourcePlan, MigrationTargetPlan, MigrationVerificationBudget, RepoErr, Repository,
        RepositoryMutationGuard,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigrationJournalPaths {
    pub source: PathBuf,
    pub target: PathBuf,
    pub enrollment: PathBuf,
    pub initialization: PathBuf,
    pub progress: PathBuf,
}

impl MigrationJournalPaths {
    fn all(&self) -> [&Path; 5] {
        [
            &self.source,
            &self.target,
            &self.enrollment,
            &self.initialization,
            &self.progress,
        ]
    }
}

/// All journals must already be durably prepared offline.
pub struct MigrationCoordinatorOptions {
    pub remote_name: String,
    pub config: RemoteConfig,
    pub journals: MigrationJournalPaths,
    pub budget: MigrationPublicationBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationPublicationState {
    Prepared,
    ConfigConfirmed,
    DependenciesConfirmed,
    PublishingRefs {
        confirmed: u32,
        total: u32,
    },
    /// All selected refs and HEAD were confirmed; independent recovery and cutover remain required.
    ReadyForIndependentVerification,
    /// The trusted host durably switched its configured target while fenced.
    HostCutoverConfirmed,
}

/// Host writer-fence capability held continuously from independent recovery through cutover.
pub trait MigrationWriteFence {
    fn check_held(&self) -> e2ee::Result<()>;
    fn covers_repository(&self, repository: &Repository) -> bool;
    fn commit_cutover(&mut self, intent: MigrationCutoverIntent<'_>) -> e2ee::Result<()>;
}

/// Private host configuration input; deliberately not serializable.
pub struct MigrationCutoverIntent<'a> {
    pub id: [u8; 32],
    pub remote_name: &'a str,
    pub config: &'a RemoteConfig,
    pub target: &'a MigrationTargetPlan,
}

/// Canonical local repository fence for supported Graft metadata commands.
pub struct RepositoryMigrationFence {
    repository: Repository,
    guard: RepositoryMutationGuard,
    intent: Option<[u8; 32]>,
}

impl RepositoryMigrationFence {
    pub fn acquire(source: &RepositorySession) -> Result<Self> {
        source.with_service(|service| {
            let repository = service
                .repository()
                .map_err(crate::repository_command_error)?;
            let guard = repository.mutation_guard().map_err(repo_err)?;
            Ok(Self { repository, guard, intent: None })
        })
    }
}

impl MigrationWriteFence for RepositoryMigrationFence {
    fn check_held(&self) -> e2ee::Result<()> {
        self.guard.check_held().map_err(fence_error)
    }
    fn covers_repository(&self, repository: &Repository) -> bool {
        self.repository.graft_dir() == repository.graft_dir()
    }
    fn commit_cutover(&mut self, intent: MigrationCutoverIntent<'_>) -> e2ee::Result<()> {
        self.check_held()?;
        if self.intent.is_some_and(|prev| prev != intent.id) {
            return Err(EncryptionError::StaleObservation);
        }
        self.intent = Some(intent.id);
        let mut config = self.repository.config().map_err(fence_error)?;
        config
            .remotes
            .insert(intent.remote_name.to_owned(), intent.config.clone());
        for target in intent.target.references().values() {
            if let Some(branch) = target.source_ref.strip_prefix("refs/heads/") {
                config.branches.insert(
                    branch.to_owned(),
                    BranchConfig {
                        remote: Some(intent.remote_name.to_owned()),
                        merge: Some(target.target_ref.clone()),
                    },
                );
            }
        }
        self.repository.write_config(&config).map_err(fence_error)?;
        self.check_held()
    }
}

fn fence_error(error: RepoErr) -> EncryptionError {
    match error {
        RepoErr::MutationBusy => EncryptionError::SessionBusy,
        RepoErr::Io(error) => EncryptionError::CheckpointUnavailable(error.kind()),
        _ => EncryptionError::StaleObservation,
    }
}

/// Fresh private directories for a recovery attempt; retry with new empty directories.
pub struct MigrationVerificationOptions {
    pub worktree: PathBuf,
    pub checkpoint: PathBuf,
    pub transfer: crate::EncryptedTransferBudget,
    pub bearer_token: String,
}

/// Process-local evidence bound to one exact migration intent; not serializable.
pub struct IndependentMigrationVerification {
    intent: [u8; 32],
    pub references: usize,
    pub repository_objects: usize,
    pub dependencies: MigrationDependencyVerification,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedIntent {
    version: u32,
    remote_name: String,
    config: RemoteConfig,
    journals: MigrationJournalPaths,
    source_digest: [u8; 32],
    target_digest: [u8; 32],
    enrollment_digest: [u8; 32],
    config_digest: [u8; 32],
    max_payload_bytes: u64,
    max_storage_commits: usize,
    max_storage_pages: u64,
    max_storage_batch_pages: u64,
    max_pack_bytes: usize,
}

impl RetainedIntent {
    fn budget(&self) -> MigrationPublicationBudget {
        MigrationPublicationBudget {
            verification: MigrationVerificationBudget {
                max_payload_bytes: self.max_payload_bytes,
                max_storage_commits: self.max_storage_commits,
                max_storage_pages: self.max_storage_pages,
            },
            max_storage_batch_pages: self.max_storage_batch_pages,
            max_pack_bytes: self.max_pack_bytes,
        }
    }
    fn digests(&self) -> [[u8; 32]; 4] {
        [
            self.source_digest,
            self.target_digest,
            self.enrollment_digest,
            self.config_digest,
        ]
    }
    fn build_remote(&self, credentials: &RemoteCredentials) -> Result<Arc<Remote>> {
        self.config
            .clone()
            .build_with_credentials(&self.remote_name, credentials)
            .map(Arc::new)
            .map_err(repo_err)
    }
    fn http_client(
        &self,
        credentials: RemoteCredentials,
        secret: SecretSession,
    ) -> Result<e2ee::EncryptedHttpClient> {
        let RemoteConfig::EncryptedHttp { url, .. } = &self.config else {
            return Err(invalid());
        };
        e2ee::EncryptedHttpClient::new(url, self.remote_name.clone(), credentials, secret)
            .map_err(http_error)
    }
}

/// Opaque trusted-host coordinator; its lease serializes processes sharing this progress journal.
pub struct EncryptedMigrationCoordinator {
    source: Arc<RepositorySession>,
    secret: SecretSession,
    lease: Arc<MigrationProgressLease>,
    intent: RetainedIntent,
    source_plan: MigrationSourcePlan,
    target_plan: MigrationTargetPlan,
    remote: Arc<Remote>,
    client: e2ee::EncryptedHttpClient,
    initialization: Arc<LeasedInitialization>,
}

struct LeasedInitialization {
    inner: Arc<e2ee::MigrationInitializationJournal>,
    lease: Arc<MigrationProgressLease>,
}

impl InitializationJournal for LeasedInitialization {
    fn load(&self, binding: &SessionBinding) -> e2ee::Result<InitializationRecord> {
        self.lease.snapshot()?;
        self.inner.load(binding)
    }
    fn advance(
        &self,
        binding: &SessionBinding,
        expected: InitializationStage,
        next: InitializationStage,
    ) -> e2ee::Result<()> {
        self.lease.snapshot()?;
        self.inner.advance(binding, expected, next)
    }
}

struct LoadedJournals {
    initial: Arc<FileInitializationJournal>,
    initial_record: InitializationRecord,
    source_plan: MigrationSourcePlan,
    target_plan: MigrationTargetPlan,
    canonical_paths: Vec<PathBuf>,
    digests: [[u8; 32]; 4],
    total_steps: u32,
}

fn encrypted(error: EncryptionError) -> SdkError {
    SdkError::new(
        crate::encryption_error_code(&error),
        "migration private state unavailable",
    )
}
fn invalid() -> SdkError {
    encrypted(EncryptionError::StaleObservation)
}
fn io_err(error: std::io::Error) -> SdkError {
    encrypted(EncryptionError::CheckpointUnavailable(error.kind()))
}
fn repo_err<E: Into<RepoErr>>(error: E) -> SdkError {
    crate::repo_error(error.into())
}
fn http_error(error: e2ee::EncryptedHttpError) -> SdkError {
    SdkError::new(
        crate::encrypted_http_error_code(&error),
        "migration encrypted transport failed",
    )
}
fn digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}
fn canonicalize(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(io_err)
}

fn ensure_disjoint(paths: &[PathBuf], others: &[PathBuf]) -> Result<()> {
    for (i, a) in paths.iter().enumerate() {
        if paths[..i]
            .iter()
            .chain(others)
            .any(|b| a.starts_with(b) || b.starts_with(a))
        {
            return Err(encrypted(EncryptionError::InvalidSessionBinding));
        }
    }
    Ok(())
}

fn load_journals(
    source: &RepositorySession,
    secret: &SecretSession,
    paths: &MigrationJournalPaths,
    require_prepared: bool,
) -> Result<LoadedJournals> {
    let canonical_paths: Vec<PathBuf> = paths
        .all()
        .into_iter()
        .map(|p| {
            if p.is_absolute() {
                canonicalize(p)
            } else {
                Err(invalid())
            }
        })
        .collect::<Result<_>>()?;
    source
        .validate_encrypted_host_directories(&canonical_paths)
        .map_err(encrypted)?;
    ensure_disjoint(&canonical_paths, &[])?;
    let binding = secret.binding();
    let initial = Arc::new(
        FileInitializationJournal::open(&paths.initialization, binding).map_err(encrypted)?,
    );
    let initial_record = initial.load(binding).map_err(encrypted)?;
    if require_prepared
        && (initial_record.stage != InitializationStage::Prepared
            || initial_record.intent.is_some())
    {
        return Err(invalid());
    }
    let source_plan = source.restore_migration_source_journal(&paths.source, binding)?;
    let target_plan = source.restore_migration_enrollment_journal(
        &paths.enrollment,
        &paths.target,
        secret,
        initial.as_ref(),
    )?;
    let enrollment = FileMigrationEnrollmentJournal::open(&paths.enrollment, binding)
        .and_then(|j| j.load(binding))
        .map_err(encrypted)?;
    let total_steps = u32::try_from(target_plan.references().len())
        .ok()
        .and_then(|c| c.checked_add(4))
        .ok_or_else(invalid)?;
    let digests = [
        digest(&source_plan.encode_private().map_err(repo_err)?),
        digest(&target_plan.encode_private().map_err(repo_err)?),
        digest(&enrollment),
        digest(initial_record.config.as_bytes()),
    ];
    Ok(LoadedJournals {
        initial,
        initial_record,
        source_plan,
        target_plan,
        canonical_paths,
        digests,
        total_steps,
    })
}

fn build_validated_remote(
    source: &RepositorySession,
    intent: &RetainedIntent,
    credentials: &RemoteCredentials,
    loaded: &LoadedJournals,
) -> Result<Arc<Remote>> {
    let remote = intent.build_remote(credentials)?;
    remote.require_encrypted_ref_journals().map_err(repo_err)?;
    remote
        .authenticate_encrypted_recovery_config(&loaded.initial_record.config)
        .map_err(repo_err)?;
    let staging = remote.encrypted_staging_directory().ok_or_else(invalid)?;
    source
        .validate_encrypted_host_directories(&[staging.to_owned()])
        .map_err(encrypted)?;
    ensure_disjoint(&[canonicalize(staging)?], &loaded.canonical_paths)?;
    Ok(remote)
}

impl EncryptedMigrationCoordinator {
    pub fn prepare(
        source: Arc<RepositorySession>,
        secret: SecretSession,
        credentials: RemoteCredentials,
        options: MigrationCoordinatorOptions,
    ) -> Result<Self> {
        let loaded = load_journals(&source, &secret, &options.journals, true)?;
        let [
            source_digest,
            target_digest,
            enrollment_digest,
            config_digest,
        ] = loaded.digests;
        let b = options.budget;
        let intent = RetainedIntent {
            version: 1,
            remote_name: options.remote_name,
            config: options.config,
            journals: options.journals,
            source_digest,
            target_digest,
            enrollment_digest,
            config_digest,
            max_payload_bytes: b.verification.max_payload_bytes,
            max_storage_commits: b.verification.max_storage_commits,
            max_storage_pages: b.verification.max_storage_pages,
            max_storage_batch_pages: b.max_storage_batch_pages,
            max_pack_bytes: b.max_pack_bytes,
        };
        validate_intent(&intent, &secret)?;
        build_validated_remote(&source, &intent, &credentials, &loaded)?;
        let bytes = serde_json::to_vec(&intent).map_err(|_| invalid())?;
        let binding = secret.binding();
        let lease = FileMigrationProgressJournal::create(
            &intent.journals.progress,
            binding,
            &bytes,
            loaded.total_steps,
        )
        .and_then(|j| j.acquire(binding))
        .map_err(encrypted)?;
        Self::restore(source, secret, credentials, Arc::new(lease))
    }

    /// Resume uses only the retained endpoint, mapping, journals and budgets.
    pub fn resume(
        source: Arc<RepositorySession>,
        secret: SecretSession,
        credentials: RemoteCredentials,
        progress_directory: &Path,
    ) -> Result<Self> {
        source
            .validate_encrypted_host_directories(&[progress_directory.to_owned()])
            .map_err(encrypted)?;
        let binding = secret.binding();
        let lease = FileMigrationProgressJournal::open(progress_directory, binding)
            .and_then(|j| j.acquire(binding))
            .map_err(encrypted)?;
        Self::restore(source, secret, credentials, Arc::new(lease))
    }

    fn restore(
        source: Arc<RepositorySession>,
        secret: SecretSession,
        credentials: RemoteCredentials,
        lease: Arc<MigrationProgressLease>,
    ) -> Result<Self> {
        let record = lease.snapshot().map_err(encrypted)?;
        let intent: RetainedIntent =
            serde_json::from_slice(record.intent()).map_err(|_| invalid())?;
        if serde_json::to_vec(&intent).map_err(|_| invalid())? != record.intent() {
            return Err(invalid());
        }
        validate_intent(&intent, &secret)?;
        let loaded = load_journals(&source, &secret, &intent.journals, false)?;
        if loaded.digests != intent.digests() || loaded.total_steps != record.total_steps() {
            return Err(invalid());
        }
        let remote = build_validated_remote(&source, &intent, &credentials, &loaded)?;
        let client = intent.http_client(credentials, secret.clone())?;
        let inner = source.migration_initialization_journal(
            &intent.journals.enrollment,
            &intent.journals.target,
            secret.clone(),
            loaded.initial,
        )?;
        Ok(Self {
            source,
            secret,
            lease: lease.clone(),
            intent,
            source_plan: loaded.source_plan,
            target_plan: loaded.target_plan,
            remote,
            client,
            initialization: Arc::new(LeasedInitialization { inner, lease }),
        })
    }

    fn validate_source(&self) -> Result<()> {
        self.source
            .validate_migration_source_plan(&self.source_plan)
    }
    fn verify_target_refs(&self, remote: &Remote) -> Result<()> {
        Repository::verify_migration_target_references(&self.target_plan, remote).map_err(repo_err)
    }

    pub fn state(&self) -> Result<MigrationPublicationState> {
        let record = self.lease.snapshot().map_err(encrypted)?;
        let total = record.total_steps();
        Ok(match record.completed_steps() {
            0 => MigrationPublicationState::Prepared,
            1 => MigrationPublicationState::ConfigConfirmed,
            2 => MigrationPublicationState::DependenciesConfirmed,
            c if c == total => MigrationPublicationState::HostCutoverConfirmed,
            c if c == total - 1 => MigrationPublicationState::ReadyForIndependentVerification,
            c => MigrationPublicationState::PublishingRefs { confirmed: c - 2, total: total - 4 },
        })
    }

    /// Execute one fixed phase; publication states never establish recovery or a write fence.
    pub fn publish_next(&mut self) -> Result<MigrationPublicationState> {
        let operation = self.secret.begin_operation().map_err(encrypted)?;
        self.validate_source()?;
        self.source
            .validate_migration_target_plan(&self.target_plan)?;
        let record = self.lease.snapshot().map_err(encrypted)?;
        let (completed, total) = (record.completed_steps(), record.total_steps());
        if completed >= total - 1 {
            return self.state();
        }
        if completed == 0 {
            match run_http(
                self.client
                    .publish_initial_config(self.initialization.clone()),
            )? {
                InitialConfigPublicationOutcome::Confirmed => {}
                InitialConfigPublicationOutcome::Conflict => return Err(invalid()),
                InitialConfigPublicationOutcome::Unconfirmed => {
                    return Err(SdkError::new(
                        SdkErrorCode::RemotePublicationUnconfirmed,
                        "migration configuration publication unconfirmed",
                    ));
                }
                InitialConfigPublicationOutcome::OutcomeUnknown { .. } => {
                    return Err(SdkError::new(
                        SdkErrorCode::RemotePublicationOutcomeUnknown,
                        "migration configuration publication outcome unknown",
                    ));
                }
            }
        } else {
            run_http(self.client.verify())?;
            let remote = self.remote.clone();
            if completed == 1 {
                self.source.publish_migration_dependencies(
                    &self.source_plan,
                    remote,
                    self.intent.budget(),
                )?;
            } else if completed < total - 2 {
                let target_ref = &self
                    .target_plan
                    .references()
                    .values()
                    .nth((completed - 2) as usize)
                    .ok_or_else(invalid)?
                    .target_ref;
                if target_ref.starts_with("refs/heads/") {
                    self.source.publish_migration_target_branch(
                        &self.target_plan,
                        remote,
                        target_ref,
                    )?;
                } else {
                    self.source.publish_migration_target_tag(
                        &self.target_plan,
                        remote,
                        target_ref,
                    )?;
                }
            } else {
                self.source
                    .publish_migration_target_head(&self.target_plan, remote)?;
            }
        }
        operation.check_active().map_err(encrypted)?;
        self.validate_source()?;
        self.lease.confirm_step(completed).map_err(encrypted)?;
        self.state()
    }

    /// Recover all selected history using a fresh unlock, checkpoint, repository and runtime.
    pub fn verify_independently(
        &mut self,
        password: zeroize::Zeroizing<Vec<u8>>,
        options: MigrationVerificationOptions,
    ) -> Result<IndependentMigrationVerification> {
        if !matches!(
            self.state()?,
            MigrationPublicationState::ReadyForIndependentVerification
                | MigrationPublicationState::HostCutoverConfirmed
        ) {
            return Err(invalid());
        }
        let op = self.secret.begin_operation().map_err(encrypted)?;
        self.validate_source()?;
        self.source.verify_migration_source_dependencies(
            &self.source_plan,
            self.intent.budget().verification,
        )?;
        let binding = self.secret.binding();
        let dirs = [
            &options.worktree,
            &options.checkpoint,
            &options.transfer.private_directory,
        ];
        let canonical: Vec<PathBuf> = dirs
            .into_iter()
            .map(|p| {
                e2ee::FileRefMutationJournalProvider::validate_directory(p, binding)
                    .map_err(encrypted)?;
                canonicalize(p)
            })
            .collect::<Result<_>>()?;
        self.source
            .validate_encrypted_host_directories(&canonical)
            .map_err(encrypted)?;
        let retained: Vec<PathBuf> = self
            .intent
            .journals
            .all()
            .into_iter()
            .map(canonicalize)
            .collect::<Result<_>>()?;
        ensure_disjoint(&canonical, &retained)?;
        for path in &canonical {
            if std::fs::read_dir(path).map_err(io_err)?.next().is_some() {
                return Err(invalid());
            }
        }
        let store = Arc::new(
            e2ee::FileCheckpointStore::create(&options.checkpoint, binding).map_err(encrypted)?,
        );
        let fresh = SessionBinding::new(
            binding.domain().to_owned(),
            binding.account().to_owned(),
            binding.repository(),
        )
        .map_err(encrypted)?;
        let secret = SecretSession::with_checkpoint_store(fresh, store).map_err(encrypted)?;
        let name = &self.intent.remote_name;
        let credentials = RemoteCredentials::explicit();
        credentials
            .set_http_bearer_token(name, options.bearer_token)
            .map_err(|_| encrypted(EncryptionError::InvalidSessionBinding))?;
        credentials
            .set_encrypted_session(name, &self.intent.config, secret.clone(), options.transfer)
            .map_err(repo_err)?;
        let client = self
            .intent
            .http_client(credentials.clone(), secret.clone())?;
        run_http(client.unlock(password))?;
        let verify_op = secret.begin_operation().map_err(encrypted)?;
        let remote = self.intent.build_remote(&credentials)?;
        self.verify_target_refs(&remote)?;
        let repo = Repository::init(&options.worktree).map_err(repo_err)?;
        let payload_bytes = repo
            .hydrate_migration_verification_objects(
                &self.source_plan,
                &remote,
                self.intent.max_payload_bytes,
            )
            .map_err(repo_err)?;
        let dependencies = verify_storage(
            &self.source_plan,
            remote.clone(),
            self.intent.budget().verification,
            payload_bytes,
        )?;
        self.verify_target_refs(&remote)?;
        run_http(client.verify())?;
        self.validate_source()?;
        verify_op.check_active().map_err(encrypted)?;
        op.check_active().map_err(encrypted)?;
        Ok(IndependentMigrationVerification {
            intent: digest(self.lease.snapshot().map_err(encrypted)?.intent()),
            references: self.target_plan.references().len(),
            repository_objects: self.source_plan.objects().len(),
            dependencies,
        })
    }

    /// Check the process-local proof's exact intent and current refs while the fence is held.
    pub fn validate_independent_verification(
        &self,
        proof: &IndependentMigrationVerification,
    ) -> Result<()> {
        if proof.intent != digest(self.lease.snapshot().map_err(encrypted)?.intent()) {
            return Err(invalid());
        }
        self.validate_source()?;
        run_http(self.client.verify())?;
        self.verify_target_refs(&self.remote)?;
        self.validate_source()
    }

    /// Perform fresh independent recovery while fenced, switch host config and confirm.
    pub fn verify_and_cutover(
        &mut self,
        fence: &mut impl MigrationWriteFence,
        password: zeroize::Zeroizing<Vec<u8>>,
        options: MigrationVerificationOptions,
    ) -> Result<IndependentMigrationVerification> {
        fence.check_held().map_err(encrypted)?;
        let repository = self
            .source
            .with_service(|s| s.repository().map_err(crate::repository_command_error))?;
        if !fence.covers_repository(&repository) {
            return Err(encrypted(EncryptionError::InvalidSessionBinding));
        }
        let proof = self.verify_independently(password, options)?;
        fence.check_held().map_err(encrypted)?;
        self.validate_independent_verification(&proof)?;
        fence
            .commit_cutover(MigrationCutoverIntent {
                id: proof.intent,
                remote_name: &self.intent.remote_name,
                config: &self.intent.config,
                target: &self.target_plan,
            })
            .map_err(encrypted)?;
        fence.check_held().map_err(encrypted)?;
        let record = self.lease.snapshot().map_err(encrypted)?;
        if record.completed_steps() < record.total_steps() {
            self.lease
                .confirm_step(record.completed_steps())
                .map_err(encrypted)?;
        }
        Ok(proof)
    }
}

fn verify_storage(
    source: &MigrationSourcePlan,
    remote: Arc<Remote>,
    budget: MigrationVerificationBudget,
    payload_bytes: u64,
) -> Result<MigrationDependencyVerification> {
    use graft::core::lsn::LSNRangeExt;
    let rt = graft::setup::setup_graft_temporary(RemoteConfig::Memory, None)
        .map_err(|e| crate::repository_command_error(e.into()))?;
    let mut expected = std::collections::BTreeMap::new();
    for snapshot in source.snapshots().values() {
        let mut target = graft::snapshot::Snapshot::empty();
        target.page_count = snapshot.page_count;
        for range in &snapshot.ranges {
            target.append(range.log.clone(), range.start..=range.end);
            let mut commits = range.commits.iter();
            for lsn in (range.start..=range.end).iter() {
                let commit = commits
                    .next()
                    .filter(|c| c.lsn == lsn)
                    .ok_or_else(invalid)?;
                let key = (range.log.clone(), lsn);
                if let Some(prev) = expected.get(&key) {
                    if prev != &commit.commit_hash {
                        return Err(invalid());
                    }
                } else if expected.len() >= budget.max_storage_commits {
                    return Err(encrypted(EncryptionError::TooLarge));
                } else {
                    expected.insert(key, commit.commit_hash.clone());
                }
            }
            if commits.next().is_some() {
                return Err(invalid());
            }
        }
        rt.snapshot_hydrate_from(target, remote.clone())
            .map_err(|e| crate::repository_command_error(e.into()))?;
        if let Some(h) = snapshot.ranges.first() {
            let head = rt
                .get_commit(&h.log, h.end)
                .map_err(|e| crate::repository_command_error(e.into()))?
                .ok_or_else(invalid)?;
            if head.page_count() != snapshot.page_count {
                return Err(invalid());
            }
        } else if !snapshot.page_count.is_empty() {
            return Err(invalid());
        }
    }
    let mut pages = 0u64;
    for ((log, lsn), hash) in &expected {
        let commit = rt
            .get_commit(log, *lsn)
            .map_err(|e| crate::repository_command_error(e.into()))?
            .ok_or_else(invalid)?;
        let count = commit
            .segment_idx()
            .map_or(0, |i| u64::from(i.page_count().to_u32()));
        pages = pages
            .checked_add(count)
            .filter(|p| *p <= budget.max_storage_pages)
            .ok_or_else(|| encrypted(EncryptionError::TooLarge))?;
        let actual = rt
            .recompute_commit_hash(log, *lsn)
            .map_err(|e| crate::repository_command_error(e.into()))?;
        if actual.as_ref() != Some(hash) {
            return Err(invalid());
        }
    }
    Ok(MigrationDependencyVerification {
        payloads: source.external_payloads().len(),
        payload_bytes,
        snapshots: source.snapshots().len(),
        storage_commits: expected.len(),
        storage_pages: pages,
    })
}

fn run_http<T>(
    future: impl std::future::Future<Output = std::result::Result<T, e2ee::EncryptedHttpError>>,
) -> Result<T> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = match RUNTIME.get() {
        Some(rt) => rt,
        None => {
            let built = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("graft-migration-io")
                .enable_all()
                .build()
                .map_err(io_err)?;
            RUNTIME.get_or_init(|| built)
        }
    };
    rt.block_on(future).map_err(http_error)
}

fn validate_intent(intent: &RetainedIntent, secret: &SecretSession) -> Result<()> {
    crate::validate_remote_name(&intent.remote_name)?;
    let RemoteConfig::EncryptedHttp { uuid, .. } = &intent.config else {
        return Err(invalid());
    };
    let h: String = secret
        .binding()
        .repository()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let expected = format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    );
    if intent.version != 1
        || *uuid != expected
        || intent.max_storage_commits == 0
        || intent.max_storage_pages == 0
        || intent.max_storage_batch_pages == 0
        || intent.max_pack_bytes < 12
    {
        return Err(invalid());
    }
    Ok(())
}
