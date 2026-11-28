use super::fetch_boundary::{GraphBudget, GraphRole};
use super::*;

pub(super) const LEGACY_PACK_PREFETCH_MAX_PACKS: usize = 128;
const LEGACY_PACK_PREFETCH_MAX_BYTES: u64 = 48 * 1024 * 1024;

impl Repository {
    pub fn read_object(&self, id: &str) -> Result<object::Object> {
        let id = object::ObjectId::from_str(id)?;
        Ok(self.object_store().read(&id)?)
    }

    pub fn remote_store(&self, remote: &str) -> Result<crate::remote::Remote> {
        validate_remote_name(remote)?;
        let config = self
            .config()?
            .remotes
            .get(remote)
            .cloned()
            .ok_or_else(|| RepoErr::RemoteNotFound(remote.to_string()))?;
        Ok(config.build_with_credentials(remote, &self.remote_credentials)?)
    }

    pub(super) fn remote_branch_refs_from_store(
        &self,
        remote: &str,
        remote_store: &crate::remote::Remote,
    ) -> Result<Vec<RemoteBranchRef>> {
        validate_remote_name(remote)?;
        let prefix = "refs/heads/";
        let mut refs = BTreeMap::<String, String>::new();
        let mut paths = Vec::new();
        for path in block_on_remote(remote_store.list_raw(prefix))? {
            if path == prefix || path.ends_with('/') {
                continue;
            }
            let Some(branch) = path.strip_prefix(prefix) else {
                continue;
            };
            validate_ref_name(branch)?;
            let branch = branch.to_string();
            paths.push((path, branch));
        }

        let remote_refs = block_on_remote(async {
            stream::iter(paths)
                .map(|(path, branch)| async move {
                    let bytes = remote_store.get_raw(&path).await?;
                    Ok::<_, RemoteErr>((path, branch, bytes))
                })
                .buffer_unordered(REMOTE_REF_READ_CONCURRENCY)
                .try_collect::<Vec<_>>()
                .await
        })?;

        for (path, branch, bytes) in remote_refs {
            let Some(bytes) = bytes else {
                continue;
            };
            refs.insert(branch, parse_remote_ref(&path, bytes)?);
        }

        Ok(refs
            .into_iter()
            .map(|(branch, head)| RemoteBranchRef { remote: remote.to_string(), branch, head })
            .collect())
    }

    pub(super) fn set_remote_head_if_absent(
        &self,
        remote_store: &crate::remote::Remote,
        branch: &str,
    ) -> Result<()> {
        if branch != self.default_branch()? {
            return Ok(());
        }

        match block_on_remote(
            remote_store.put_raw_if_not_exists(HEAD_FILE, Head::branch(branch).serialize()),
        ) {
            Ok(()) => Ok(()),
            Err(RepoErr::Remote(err)) if err.precondition_failed() => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(super) fn remote_object_ids(
        &self,
        remote: &crate::remote::Remote,
    ) -> Result<BTreeSet<object::ObjectId>> {
        let mut objects = BTreeSet::new();
        for path in block_on_remote(remote.list_raw(DIR_OBJECTS))? {
            if let Some(id) = remote_loose_object_id(&path)? {
                objects.insert(id);
            }
        }

        for index in fetch_remote_object_pack_indexes(
            remote,
            Some(&self.graft_dir.join(DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES)),
        )? {
            for entry in index.objects {
                objects.insert(entry.id);
            }
        }

        Ok(objects)
    }

    pub(super) fn fetch_packed_object_bytes(
        &self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
        pack_cache: &mut RemoteObjectPackCache,
    ) -> Result<Option<Bytes>> {
        let hit = pack_cache.locate_object(remote, id)?;
        let Some((pack, offset, len, size)) = hit else {
            return Ok(None);
        };
        let end = offset
            .checked_add(len)
            .ok_or_else(|| RepoErr::InvalidRemoteObject {
                path: pack.clone(),
                message: format!("pack entry for object {id} overflows u64 range"),
            })?;
        if remote
            .buffered_read_limit()
            .is_some_and(|limit| size > limit as u64)
        {
            // AEAD authenticates every covering chunk. The caller independently
            // validates the returned canonical object's authoritative BLAKE3 ID.
            return Ok(Some(block_on_remote(
                remote.get_raw_range(&pack, offset..end),
            )?));
        }
        let pack_bytes = pack_cache.pack_bytes(remote, &pack)?;
        let offset = usize::try_from(offset).map_err(|_| RepoErr::InvalidRemoteObject {
            path: pack.clone(),
            message: format!("pack entry for object {id} offset does not fit in usize"),
        })?;
        let end = usize::try_from(end).map_err(|_| RepoErr::InvalidRemoteObject {
            path: pack.clone(),
            message: format!("pack entry for object {id} end does not fit in usize"),
        })?;
        if end > pack_bytes.len() {
            return Err(RepoErr::InvalidRemoteObject {
                path: pack,
                message: format!("pack entry for object {id} extends past pack length"),
            });
        }
        if remote.buffered_read_limit().is_some() && !pack_cache.imported_packs.contains(&pack) {
            self.import_buffered_remote_pack(&pack, &pack_bytes, pack_cache)?;
        }
        Ok(Some(pack_bytes.slice(offset..end)))
    }

    fn import_buffered_remote_pack(
        &self,
        pack: &str,
        pack_bytes: &[u8],
        pack_cache: &mut RemoteObjectPackCache,
    ) -> Result<()> {
        // A graph's ID order does not follow pack placement. Merely retaining
        // a bounded LRU causes repeated downloads when that graph exceeds the
        // cache. Validate and publish each entry to the canonical loose store
        // once while this admitted pack is resident; dependency/role validation
        // still happens when the authoritative graph reaches each object.
        if !pack_bytes.starts_with(REMOTE_OBJECT_PACK_MAGIC) {
            return Err(RepoErr::InvalidRemoteObject {
                path: pack.into(),
                message: "pack header is invalid".into(),
            });
        }
        let indexes = pack_cache
            .indexes
            .as_ref()
            .expect("pack index initialized")
            .iter()
            .filter(|index| index.pack == pack);
        for entry in indexes.flat_map(|index| &index.objects) {
            cancellation_checkpoint()?;
            let start = usize::try_from(entry.offset).ok();
            let finish = entry
                .offset
                .checked_add(entry.len)
                .and_then(|value| usize::try_from(value).ok());
            let bytes = start
                .zip(finish)
                .and_then(|(start, finish)| pack_bytes.get(start..finish))
                .ok_or_else(|| RepoErr::InvalidRemoteObject {
                    path: pack.into(),
                    message: format!("pack entry for object {} is out of bounds", entry.id),
                })?;
            let missing = !self.object_store().path_for(&entry.id).exists();
            let object = self.object_store().write_raw_validated(&entry.id, bytes)?;
            if missing && matches!(object, object::Object::Commit(_)) {
                pack_cache.imported_commits.insert(entry.id.clone());
            }
        }
        pack_cache.imported_packs.insert(pack.into());
        Ok(())
    }

    /// Resolve and validate the complete immutable graph, collecting missing
    /// external content exactly once without fetching its body.
    pub(super) fn fetch_graph_metadata(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
        boundary: &fetch_boundary::FetchBoundary,
    ) -> Result<(usize, BTreeMap<object::ObjectId, u64>)> {
        let budget = GraphBudget::new(remote);
        let mut stack = vec![(object::ObjectId::from_str(head)?, GraphRole::Commit)];
        let mut seen = BTreeSet::new();
        let mut payloads = BTreeMap::new();
        let mut commits = 0;
        let mut pack_cache = RemoteObjectPackCache::persistent(
            self.graft_dir.join(DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES),
        );
        while let Some((id, role)) = stack.pop() {
            cancellation_checkpoint()?;
            if boundary.contains(&id, role) || seen.contains(&(id.clone(), role)) {
                continue;
            }
            budget.admit(seen.len(), 1)?;
            seen.insert((id.clone(), role));
            let object = match self.object_store().read_raw(&id)? {
                Some(bytes) => {
                    let actual = object::ObjectId::for_bytes(&bytes);
                    if actual != id {
                        return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                            expected: id,
                            actual,
                        }));
                    }
                    object::Object::decode(&bytes)?
                }
                None => {
                    let object = self.fetch_remote_object(remote, &id, &mut pack_cache)?;
                    if matches!(object, object::Object::Commit(_)) {
                        commits += 1;
                        pack_cache.imported_commits.remove(&id);
                    }
                    object
                }
            };
            if pack_cache.imported_commits.remove(&id) {
                commits += 1;
            }
            role.validate(&id, &object)?;
            match object {
                object::Object::Commit(commit) => {
                    budget.admit(stack.len(), commit.parents.len().saturating_add(1))?;
                    stack.push((commit.tree, GraphRole::Tree));
                    stack.extend(commit.parents.into_iter().map(|id| (id, GraphRole::Commit)));
                }
                object::Object::Tree(tree) => {
                    budget.admit(stack.len(), tree.entries.len())?;
                    stack.extend(
                        tree.entries
                            .into_iter()
                            .map(|entry| (entry.oid, GraphRole::entry(entry.mode))),
                    );
                }
                object::Object::Blob(object::BlobObject::LargeFilePointer(pointer)) => {
                    if let Some(previous) = payloads.insert(pointer.content_hash, pointer.size)
                        && previous != pointer.size
                    {
                        return Err(RepoErr::InvalidRemoteObject {
                            path: id.to_string(),
                            message: "external payload has conflicting sizes".into(),
                        });
                    }
                }
                _ => {}
            }
        }
        let mut missing = BTreeMap::new();
        for (id, size) in payloads {
            if self.large_file_content_path(&id).exists() {
                self.verify_cached_large_file_content(remote, &id, size)?;
            } else {
                missing.insert(id, size);
            }
        }
        Ok((commits, missing))
    }

    pub(super) fn fetch_commit_chain(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
    ) -> Result<usize> {
        self.fetch_commit_chain_with_boundary(
            remote,
            head,
            &fetch_boundary::FetchBoundary::default(),
        )
    }

    pub(super) fn fetch_commit_chain_with_boundary(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
        boundary: &fetch_boundary::FetchBoundary,
    ) -> Result<usize> {
        self.fetch_commit_graph_with_boundary(remote, head, boundary)
            .map(|(count, _)| count)
    }

    pub(super) fn fetch_commit_graph_with_boundary(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
        boundary: &fetch_boundary::FetchBoundary,
    ) -> Result<(usize, BTreeSet<String>)> {
        let mut pack_cache = RemoteObjectPackCache::persistent(
            self.graft_dir.join(DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES),
        );
        self.fetch_commit_chain_cached(remote, head, boundary, &mut pack_cache)
    }

    fn fetch_commit_chain_cached(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
        boundary: &fetch_boundary::FetchBoundary,
        pack_cache: &mut RemoteObjectPackCache,
    ) -> Result<(usize, BTreeSet<String>)> {
        let mut count = 0;
        let budget = GraphBudget::new(remote);
        let mut stack = vec![head.to_string()];
        let mut seen = BTreeSet::<String>::new();
        // Immutable subtrees are shared across commits. Validate their complete
        // object graphs once per fetch, without retaining trust across requests.
        let mut fetched_objects = BTreeSet::new();
        let head_id = object::ObjectId::from_str(head)?;
        if self.object_store().read_raw(&head_id)?.is_none() {
            self.prefetch_commit_pack_chain(remote, &head_id, pack_cache)?;
        }
        if remote.buffered_read_limit().is_none() {
            self.prefetch_local_large_file_contents(remote, &head_id, boundary)?;
        }
        while let Some(id) = stack.pop() {
            cancellation_checkpoint()?;
            if boundary.contains(&id.parse()?, GraphRole::Commit) || seen.contains(&id) {
                continue;
            }
            budget.admit(seen.len().saturating_add(fetched_objects.len()), 1)?;
            seen.insert(id.clone());

            let object_id = object::ObjectId::from_str(&id)?;
            let commit = match self.read_commit_object(&object_id)? {
                Some(commit) => {
                    if pack_cache.imported_commits.remove(&object_id) {
                        count += 1;
                    }
                    commit
                }
                None => {
                    let object = self.fetch_remote_object(remote, &object_id, pack_cache)?;
                    let object::Object::Commit(commit) = object else {
                        return Err(RepoErr::InvalidRemoteObject {
                            path: object::LooseObjectStore::relative_path(&object_id),
                            message: "expected commit object".to_string(),
                        });
                    };
                    count += 1;
                    pack_cache.imported_commits.remove(&object_id);
                    commit
                }
            };

            self.fetch_object_graph(
                remote,
                &commit.tree,
                pack_cache,
                &mut fetched_objects,
                boundary,
                seen.len(),
            )?;
            budget.admit(stack.len(), commit.parents.len())?;
            for parent in commit.parents {
                stack.push(parent.to_string());
            }
        }
        if !pack_cache.pending_payloads.is_empty() {
            // Payload concurrency shares the host's raw plaintext budget with
            // resident packs. This graph no longer needs their backing buffers.
            pack_cache.packs.clear();
            pack_cache.pack_order.clear();
            self.prefetch_large_file_payloads(
                remote,
                std::mem::take(&mut pack_cache.pending_payloads),
            )?;
        }
        cancellation_checkpoint()?;
        // Reuse the authoritative traversal for imported-commit accounting.
        // A separate ancestry scan would reread and decode every commit solely
        // to rediscover this same set. It is returned only after closure passes.
        Ok((count, seen))
    }

    /// Imports repository packs from a verified fetch-bundle into the loose object store.
    ///
    /// The bundle's ancestry is only a transport hint. Every entry is decoded and hashed before
    /// it becomes visible locally, preserving the same trust boundary as ordinary lazy fetches.
    pub(super) fn import_remote_object_pack_bundle(&self, root: &Path) -> Result<BTreeSet<String>> {
        let pack_root = root.join(DIR_OBJECTS_PACK);
        if !pack_root.is_dir() {
            return Ok(BTreeSet::new());
        }
        let mut index_paths = fs::read_dir(&pack_root)?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "idx"))
            .collect::<Vec<_>>();
        index_paths.sort();

        let mut imported_commits = BTreeSet::new();
        for index_path in index_paths {
            let index_bytes = fs::read(&index_path)?;
            let name = index_path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| RepoErr::InvalidRemoteObject {
                    path: index_path.display().to_string(),
                    message: "pack index path is not UTF-8".to_string(),
                })?;
            let remote_index_path = format!("{DIR_OBJECTS_PACK}/{name}");
            let index = decode_remote_object_pack_index(&remote_index_path, &index_bytes)?;
            let expected_pack = format!(
                "{DIR_OBJECTS_PACK}/{}.pack",
                name.strip_suffix(".idx")
                    .expect("index paths are filtered by extension")
            );
            if index.pack != expected_pack {
                return Err(RepoErr::InvalidRemoteObject {
                    path: remote_index_path,
                    message: "pack index points to a different bundle member".to_string(),
                });
            }
            use std::io::{Read, Seek, SeekFrom};
            let mut pack_file = fs::File::open(root.join(&index.pack))?;
            let pack_length = pack_file.metadata()?.len();
            let mut magic = vec![0; REMOTE_OBJECT_PACK_MAGIC.len()];
            pack_file.read_exact(&mut magic)?;
            if magic != REMOTE_OBJECT_PACK_MAGIC {
                return Err(RepoErr::InvalidRemoteObject {
                    path: index.pack,
                    message: "pack header is invalid".to_string(),
                });
            }

            for commit in &index.commits {
                if self.object_store().read_raw(&commit.id)?.is_none() {
                    imported_commits.insert(commit.id.to_string());
                }
            }
            for entry in &index.objects {
                entry
                    .offset
                    .checked_add(entry.len)
                    .filter(|end| *end <= pack_length)
                    .ok_or_else(|| RepoErr::InvalidRemoteObject {
                        path: index.pack.clone(),
                        message: format!("pack entry for object {} is out of bounds", entry.id),
                    })?;
                let length =
                    usize::try_from(entry.len).map_err(|_| RepoErr::InvalidRemoteObject {
                        path: index.pack.clone(),
                        message: "pack object length exceeds usize".into(),
                    })?;
                let mut bytes = vec![0; length];
                pack_file.seek(SeekFrom::Start(entry.offset))?;
                pack_file.read_exact(&mut bytes)?;
                self.object_store().write_raw_validated(&entry.id, &bytes)?;
            }

            if let Some(cache_path) = remote_object_pack_index_cache_path(
                &self.graft_dir.join(DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES),
                &remote_index_path,
            ) {
                let _ = write_remote_object_pack_index_cache(&cache_path, &index_bytes);
            }
        }
        Ok(imported_commits)
    }

    /// Prefetches every immutable object pack on the advertised commit path from `head` to an
    /// already-local ancestor in one remote read bundle.
    ///
    /// Pack ancestry is only a performance hint. A missing or legacy hint falls through to the
    /// ordinary object-by-object path, and every decoded object is still verified by its ID.
    pub(super) fn prefetch_commit_pack_chain(
        &self,
        remote: &crate::remote::Remote,
        head: &object::ObjectId,
        pack_cache: &mut RemoteObjectPackCache,
    ) -> Result<()> {
        let chain_trace = crate::trace::PushTraceSpan::new("remote_pack_chain");
        let budget = GraphBudget::new(remote);
        let indexes = pack_cache.indexes(remote)?;
        let mut advertised = BTreeMap::<object::ObjectId, (String, Vec<object::ObjectId>)>::new();
        let pack_sizes = remote_object_pack_extents(indexes);
        for index in indexes {
            for commit in &index.commits {
                advertised
                    .entry(commit.id.clone())
                    .or_insert_with(|| (index.pack.clone(), commit.parents.clone()));
            }
        }

        let mut stack = vec![head.clone()];
        let mut seen = BTreeSet::new();
        let mut pack_order = Vec::new();
        let mut discovered_packs = BTreeSet::new();
        let mut unresolved = false;
        while let Some(id) = stack.pop() {
            if seen.contains(&id) || self.object_store().read_raw(&id)?.is_some() {
                continue;
            }
            budget.admit(seen.len(), 1)?;
            seen.insert(id.clone());
            let Some((pack, parents)) = advertised.get(&id) else {
                unresolved = true;
                continue;
            };
            if discovered_packs.insert(pack.clone()) {
                pack_order.push(pack.clone());
            }
            budget.admit(stack.len(), parents.len())?;
            stack.extend(parents.iter().cloned());
        }

        // Pack indexes written before ancestry hints were introduced remain format-v1
        // compatible. For a bounded legacy repository, fetching those small packs together trades
        // a strictly capped amount of possible cross-branch overfetch for far fewer authenticated
        // round trips. Large repositories keep the exact lazy fallback.
        let mut legacy_candidates = BTreeSet::new();
        if unresolved {
            let mut legacy = BTreeMap::<String, u64>::new();
            for index in indexes.iter().filter(|index| index.commits.is_empty()) {
                legacy.insert(
                    index.pack.clone(),
                    pack_sizes.get(index.pack.as_str()).copied().unwrap_or(0),
                );
            }
            let legacy_bytes = legacy
                .values()
                .try_fold(0_u64, |total, bytes| total.checked_add(*bytes));
            if legacy.len() <= LEGACY_PACK_PREFETCH_MAX_PACKS
                && legacy_bytes.is_some_and(|bytes| bytes <= LEGACY_PACK_PREFETCH_MAX_BYTES)
            {
                for pack in legacy.into_keys() {
                    legacy_candidates.insert(pack.clone());
                    if discovered_packs.insert(pack.clone()) {
                        pack_order.push(pack);
                    }
                }
            }
        }
        // Keep speculative memory bounded. The order begins at the requested head, so an
        // oversized history still accelerates the most immediately useful prefix and lets the
        // authoritative lazy path fetch the remainder as needed.
        let mut packs = BTreeSet::new();
        let mut selected_bytes = 0_u64;
        for pack in &pack_order {
            let bytes = pack_sizes.get(pack.as_str()).copied().unwrap_or(0);
            let Some(next_bytes) = selected_bytes.checked_add(bytes) else {
                break;
            };
            if packs.len() == LEGACY_PACK_PREFETCH_MAX_PACKS
                || next_bytes
                    > remote
                        .buffered_read_limit()
                        .map_or(LEGACY_PACK_PREFETCH_MAX_BYTES, |limit| {
                            LEGACY_PACK_PREFETCH_MAX_BYTES.min(limit as u64)
                        })
            {
                break;
            }
            packs.insert(pack.clone());
            selected_bytes = next_bytes;
        }
        let legacy_packs = packs.intersection(&legacy_candidates).count() as u64;
        let prefetched = pack_cache.prefetch_packs(remote, &packs)?;
        chain_trace.finish(&[
            ("discovered_packs", pack_order.len() as u64),
            ("selected_packs", packs.len() as u64),
            ("selected_bytes", selected_bytes),
            ("prefetched_packs", prefetched as u64),
            ("legacy_packs", legacy_packs),
            ("unresolved", u64::from(unresolved)),
        ]);
        Ok(())
    }

    pub(super) fn push_commit_chain(
        &self,
        remote: &crate::remote::Remote,
        head: &str,
        stop_at: Option<&str>,
    ) -> Result<PreparedObjectPush> {
        #[cfg(all(feature = "e2ee", any(unix, windows)))]
        if remote.buffered_read_limit().is_some() {
            return self.push_encrypted_commit_chain(remote, head, stop_at);
        }
        let negotiation_trace = crate::trace::PushTraceSpan::new("object_negotiation");
        let remote_objects = match stop_at {
            Some(stop_at) => self.advertised_remote_object_ids(stop_at)?,
            None => self.remote_object_ids(remote)?,
        };
        negotiation_trace.finish(&[("remote_objects", remote_objects.len() as u64)]);
        let discovery_trace = crate::trace::PushTraceSpan::new("object_discovery_and_hash");
        let stop_commits = stop_at
            .map(|id| self.commit_ancestors_inclusive(id))
            .transpose()?
            .unwrap_or_default();
        let mut commits = Vec::new();
        let mut objects = BTreeMap::<object::ObjectId, Vec<u8>>::new();
        let mut external_payloads = BTreeMap::<object::ObjectId, u64>::new();
        let mut stack = vec![head.to_string()];
        let mut seen = BTreeMap::<String, ()>::new();
        while let Some(id) = stack.pop() {
            if seen.insert(id.clone(), ()).is_some() {
                continue;
            }
            if stop_commits.contains(&id) {
                continue;
            }
            let object_id = object::ObjectId::from_str(&id)?;
            if remote_objects.contains(&object_id) {
                continue;
            }

            let Some(bytes) = self.object_store().read_raw(&object_id)? else {
                return Err(RepoErr::CommitNotFound(id));
            };
            let object = object::Object::decode(&bytes)?;
            let actual = object::ObjectId::for_bytes(&bytes);
            if actual != object_id {
                return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                    expected: object_id,
                    actual,
                }));
            }
            let object::Object::Commit(commit) = object else {
                return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "commit",
                    message: format!("object {id} is not a commit"),
                }));
            };
            let commit_id = object::ObjectId::from_str(&id)?;
            commits.push(RemoteObjectPackCommit {
                id: commit_id.clone(),
                parents: commit.parents.clone(),
            });
            objects.insert(commit_id.clone(), bytes);
            self.collect_object_graph_for_pack(
                &commit.tree,
                &remote_objects,
                &mut objects,
                &mut external_payloads,
            )?;
            for parent in &commit.parents {
                stack.push(parent.to_string());
            }
        }

        let count = commits.len();
        let object_count = objects.len() as u64;
        let external_count = external_payloads.len() as u64;
        discovery_trace.finish(&[
            ("commits", count as u64),
            ("objects", object_count),
            ("external_payloads", external_count),
        ]);
        let payload_negotiation_trace =
            crate::trace::PushTraceSpan::new("external_payload_negotiation");
        let external_payloads =
            self.missing_remote_large_file_payloads(remote, external_payloads)?;
        let missing_external_count = external_payloads.len() as u64;
        let missing_external_bytes = external_payloads.values().copied().sum();
        payload_negotiation_trace.finish(&[
            ("candidates", external_count),
            ("existing", external_count - missing_external_count),
            ("missing", missing_external_count),
        ]);
        let large_file_trace = crate::trace::PushTraceSpan::new("large_file_prepare");
        let bundle_objects = self.prepare_large_file_contents(external_payloads)?;
        large_file_trace.finish(&[
            ("objects", missing_external_count),
            ("bytes", missing_external_bytes),
        ]);
        let pack_trace = crate::trace::PushTraceSpan::new("object_pack_build");
        let pack = self.prepare_object_pack(objects, commits)?;
        pack_trace.finish(&[("objects", object_count)]);
        Ok(PreparedObjectPush { commits: count, pack, bundle_objects })
    }

    fn advertised_remote_object_ids(&self, stop_at: &str) -> Result<BTreeSet<object::ObjectId>> {
        let stop_at = object::ObjectId::from_str(stop_at)?;
        if self.object_store().read_raw(&stop_at)?.is_none() {
            return Ok(BTreeSet::new());
        }

        let mut objects = BTreeMap::new();
        let mut external_payloads = BTreeMap::new();
        self.collect_object_graph_for_pack(
            &stop_at,
            &BTreeSet::new(),
            &mut objects,
            &mut external_payloads,
        )?;
        Ok(objects.into_keys().collect())
    }

    pub(super) fn missing_remote_large_file_payloads(
        &self,
        remote: &crate::remote::Remote,
        external_payloads: BTreeMap<object::ObjectId, u64>,
    ) -> Result<BTreeMap<object::ObjectId, u64>> {
        let missing = block_on_remote(async {
            stream::iter(external_payloads)
                .map(|(id, size)| async move {
                    let path = large_file_content_relative_path(&id);
                    let exists = remote.has_raw(&path).await?;
                    Ok::<_, RemoteErr>((id, size, exists))
                })
                .buffer_unordered(REMOTE_EXTERNAL_PAYLOAD_PROBE_CONCURRENCY)
                .try_filter_map(
                    |(id, size, exists)| async move { Ok((!exists).then_some((id, size))) },
                )
                .try_collect::<Vec<_>>()
                .await
        })?;
        Ok(missing.into_iter().collect())
    }

    pub(super) fn commit_ancestors_inclusive(&self, head: &str) -> Result<BTreeSet<String>> {
        let mut ancestors = BTreeSet::new();
        let mut stack = vec![head.to_string()];
        while let Some(id) = stack.pop() {
            if !ancestors.insert(id.clone()) {
                continue;
            }
            let summary = match self.read_commit_summary(&id) {
                Ok(summary) => summary,
                Err(RepoErr::CommitNotFound(_)) => continue,
                Err(err) => return Err(err),
            };
            stack.extend(summary.parents);
        }
        Ok(ancestors)
    }

    pub(super) fn collect_object_graph_for_pack(
        &self,
        id: &object::ObjectId,
        remote_objects: &BTreeSet<object::ObjectId>,
        objects: &mut BTreeMap<object::ObjectId, Vec<u8>>,
        external_payloads: &mut BTreeMap<object::ObjectId, u64>,
    ) -> Result<()> {
        if remote_objects.contains(id) || objects.contains_key(id) {
            return Ok(());
        }

        let Some(bytes) = self.object_store().read_raw(id)? else {
            return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "object",
                message: format!("missing local object {id}"),
            }));
        };
        let object = object::Object::decode(&bytes)?;
        let actual = object::ObjectId::for_bytes(&bytes);
        if actual != *id {
            return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                expected: id.clone(),
                actual,
            }));
        }

        objects.insert(id.clone(), bytes);
        match object {
            object::Object::Commit(commit) => {
                self.collect_object_graph_for_pack(
                    &commit.tree,
                    remote_objects,
                    objects,
                    external_payloads,
                )?;
            }
            object::Object::Tree(tree) => {
                for entry in tree.entries {
                    self.collect_object_graph_for_pack(
                        &entry.oid,
                        remote_objects,
                        objects,
                        external_payloads,
                    )?;
                }
            }
            object::Object::Blob(object::BlobObject::LargeFilePointer(pointer)) => {
                match external_payloads.insert(pointer.content_hash, pointer.size) {
                    Some(size) if size != pointer.size => {
                        return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                            kind: "large-file-pointer",
                            message: "same content hash referenced with different sizes"
                                .to_string(),
                        }));
                    }
                    _ => {}
                }
            }
            object::Object::Blob(_) | object::Object::Tag(_) => {}
        }
        Ok(())
    }

    pub(super) fn prepare_large_file_contents(
        &self,
        external_payloads: BTreeMap<object::ObjectId, u64>,
    ) -> Result<Vec<crate::remote::RemoteBundleObject>> {
        let mut objects = Vec::with_capacity(external_payloads.len());
        for (id, size) in external_payloads {
            let bytes = self.read_large_file_content(&id, size)?;
            let path = large_file_content_relative_path(&id);
            objects.push(crate::remote::RemoteBundleObject::new(
                path,
                [Bytes::from(bytes)],
                true,
            )?);
        }
        Ok(objects)
    }

    pub(super) fn prepare_object_pack(
        &self,
        objects: BTreeMap<object::ObjectId, Vec<u8>>,
        mut commits: Vec<RemoteObjectPackCommit>,
    ) -> Result<Option<crate::remote::RemoteObjectPack>> {
        if objects.is_empty() {
            return Ok(None);
        }

        let mut pack = REMOTE_OBJECT_PACK_MAGIC.to_vec();
        let mut entries = Vec::with_capacity(objects.len());
        for (id, bytes) in objects {
            let offset = pack.len() as u64;
            let len = bytes.len() as u64;
            pack.extend_from_slice(&bytes);
            entries.push(RemoteObjectPackEntry { id, offset, len });
        }

        let pack_id = blake3::hash(&pack).to_hex().to_string();
        let pack_path = format!("{DIR_OBJECTS_PACK}/{pack_id}.pack");
        let index_path = format!("{DIR_OBJECTS_PACK}/{pack_id}.idx");
        commits.sort_by(|left, right| left.id.cmp(&right.id));
        commits.dedup_by(|left, right| left.id == right.id);
        let index = RemoteObjectPackIndex {
            version: REMOTE_OBJECT_PACK_VERSION,
            pack: pack_path,
            objects: entries,
            commits,
        };
        let index_bytes =
            serde_json::to_vec(&index).map_err(|err| RepoErr::InvalidRemoteObject {
                path: index_path.clone(),
                message: format!("failed to encode pack index: {err}"),
            })?;

        Ok(Some(crate::remote::RemoteObjectPack::new(
            pack_id,
            Bytes::from(pack),
            Bytes::from(index_bytes),
        )))
    }

    pub(super) fn fetch_object_graph(
        &self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
        pack_cache: &mut RemoteObjectPackCache,
        fetched_objects: &mut BTreeSet<(object::ObjectId, GraphRole)>,
        boundary: &fetch_boundary::FetchBoundary,
        visited_commits: usize,
    ) -> Result<()> {
        let budget = GraphBudget::new(remote);
        let mut pending = vec![(id.clone(), GraphRole::Tree)];
        while let Some((id, role)) = pending.pop() {
            if boundary.contains(&id, role) || fetched_objects.contains(&(id.clone(), role)) {
                continue;
            }
            budget.admit(visited_commits.saturating_add(fetched_objects.len()), 1)?;
            fetched_objects.insert((id.clone(), role));
            let object = match self.object_store().read_raw(&id)? {
                Some(bytes) => {
                    let object = object::Object::decode(&bytes)?;
                    let actual = object::ObjectId::for_bytes(&bytes);
                    if actual != id {
                        return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                            expected: id.clone(),
                            actual,
                        }));
                    }
                    object
                }
                None => self.fetch_remote_object(remote, &id, pack_cache)?,
            };
            role.validate(&id, &object)?;
            match object {
                object::Object::Tree(tree) => {
                    budget.admit(pending.len(), tree.entries.len())?;
                    for entry in tree.entries {
                        pending.push((entry.oid, GraphRole::entry(entry.mode)));
                    }
                }
                object::Object::Blob(object::BlobObject::LargeFilePointer(pointer)) => {
                    if let Some(maximum) = remote.buffered_read_limit()
                        && pointer.size <= (maximum / 4).min(4 * 1024 * 1024) as u64
                        && !self.large_file_content_path(&pointer.content_hash).exists()
                    {
                        // This graph walk has already authenticated the pointer
                        // identity and role. Queue only bounded small payloads;
                        // no second scan of all local commits/trees is needed.
                        queue_large_file_payload(
                            &mut pack_cache.pending_payloads,
                            pointer.content_hash,
                            pointer.size,
                            budget,
                        )?;
                    } else {
                        self.fetch_large_file_content(remote, &pointer.content_hash, pointer.size)?;
                    }
                }
                object::Object::Blob(_) | object::Object::Tag(_) | object::Object::Commit(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn fetch_remote_object(
        &self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
        pack_cache: &mut RemoteObjectPackCache,
    ) -> Result<object::Object> {
        let path = object::LooseObjectStore::relative_path(id);
        let bytes = match self.fetch_packed_object_bytes(remote, id, pack_cache)? {
            Some(bytes) => bytes,
            None => block_on_remote(remote.get_raw(&path))?.ok_or_else(|| {
                RepoErr::InvalidRemoteObject {
                    path: path.clone(),
                    message: "missing object".to_string(),
                }
            })?,
        };
        Ok(self.object_store().write_raw_validated(id, &bytes)?)
    }

    pub(super) fn fetch_large_file_content(
        &self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
        size: u64,
    ) -> Result<()> {
        if self.large_file_content_path(id).exists() {
            self.verify_cached_large_file_content(remote, id, size)?;
            return Ok(());
        }

        let path = large_file_content_relative_path(id);
        #[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
        if remote.buffered_read_limit().is_some() {
            let mut file =
                block_on_remote(remote.download_encrypted_file(&path))?.ok_or_else(|| {
                    RepoErr::InvalidRemoteObject {
                        path: path.clone(),
                        message: format!("missing external payload {id}"),
                    }
                })?;
            // The transport has checked the full envelope digest. Repository
            // content identity is BLAKE3 and must also pass before publication.
            let mut hasher = blake3::Hasher::new();
            std::io::copy(&mut file, &mut hasher)?;
            let actual = object::ObjectId::from_str(hasher.finalize().to_hex().as_str())?;
            if file.metadata()?.len() != size || actual != *id {
                return Err(RepoErr::InvalidRemoteObject {
                    path,
                    message: "external payload size or content identity mismatch".into(),
                });
            }
            use std::io::Seek;
            file.rewind()?;
            let target = self.large_file_content_path(id);
            let parent = target.parent().expect("large-file content has parent");
            fs::create_dir_all(parent)?;
            let mut staged = tempfile::NamedTempFile::new_in(parent)?;
            std::io::copy(&mut file, staged.as_file_mut())?;
            staged.as_file().sync_all()?;
            staged.persist(&target).map_err(|error| error.error)?;
            return Ok(());
        }
        let bytes = block_on_remote(remote.get_raw(&path))?.ok_or_else(|| {
            RepoErr::InvalidRemoteObject {
                path: path.clone(),
                message: format!("missing external payload {id}"),
            }
        })?;
        let bytes = bytes.to_vec();
        validate_large_file_content(id, size, &bytes)?;
        self.write_large_file_content(id, &bytes)?;
        Ok(())
    }

    fn verify_cached_large_file_content(
        &self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
        size: u64,
    ) -> Result<()> {
        #[cfg(all(feature = "e2ee", any(unix, windows)))]
        if remote.buffered_read_limit().is_some() {
            self.verify_encrypted_file_payload(id, size)?;
            return Ok(());
        }
        let _ = remote;
        self.read_large_file_content(id, size)?;
        Ok(())
    }

    /// Packs expose file pointers before their payloads are fetched. Download
    /// small missing payloads concurrently; four active requests share the
    /// encrypted host's plaintext budget (or 16 MiB on other hosts). Larger
    /// files and graphs absent from the pack retain the authoritative fallback.
    fn prefetch_local_large_file_contents(
        &self,
        remote: &crate::remote::Remote,
        head: &object::ObjectId,
        boundary: &fetch_boundary::FetchBoundary,
    ) -> Result<()> {
        let budget = GraphBudget::new(remote);
        let mut stack = vec![(head.clone(), GraphRole::Commit)];
        let mut seen = BTreeSet::new();
        let mut payloads = BTreeMap::new();
        while let Some((id, role)) = stack.pop() {
            if boundary.contains(&id, role) || seen.contains(&(id.clone(), role)) {
                continue;
            }
            budget.admit(seen.len(), 1)?;
            seen.insert((id.clone(), role));
            let Some(bytes) = self.object_store().read_raw(&id)? else {
                continue;
            };
            let actual = object::ObjectId::for_bytes(&bytes);
            if actual != id {
                return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                    expected: id,
                    actual,
                }));
            }
            let value = object::Object::decode(&bytes)?;
            role.validate(&id, &value)?;
            match value {
                object::Object::Commit(commit) => {
                    budget.admit(stack.len(), commit.parents.len().saturating_add(1))?;
                    stack.push((commit.tree, GraphRole::Tree));
                    stack.extend(commit.parents.into_iter().map(|id| (id, GraphRole::Commit)));
                }
                object::Object::Tree(tree) => {
                    budget.admit(stack.len(), tree.entries.len())?;
                    stack.extend(
                        tree.entries
                            .into_iter()
                            .map(|entry| (entry.oid, GraphRole::entry(entry.mode))),
                    );
                }
                object::Object::Blob(object::BlobObject::LargeFilePointer(pointer))
                    if pointer.size
                        <= remote
                            .buffered_read_limit()
                            .map_or(4 * 1024 * 1024, |limit| (limit / 4).min(4 * 1024 * 1024))
                            as u64
                        && !self.large_file_content_path(&pointer.content_hash).exists() =>
                {
                    if let Some(previous) =
                        payloads.insert(pointer.content_hash.clone(), pointer.size)
                        && previous != pointer.size
                    {
                        return Err(RepoErr::InvalidRemoteObject {
                            path: id.to_string(),
                            message: "external payload has conflicting sizes".into(),
                        });
                    }
                }
                _ => {}
            }
        }
        self.prefetch_large_file_payloads(remote, payloads)
    }

    fn prefetch_large_file_payloads(
        &self,
        remote: &crate::remote::Remote,
        payloads: BTreeMap<object::ObjectId, u64>,
    ) -> Result<()> {
        cancellation_checkpoint()?;
        block_on_remote(async {
            let result = stream::iter(payloads)
                .map(Ok::<_, RepoErr>)
                .try_for_each_concurrent(4, |(id, size)| async move {
                    cancellation_checkpoint()?;
                    let path = large_file_content_relative_path(&id);
                    let bytes = remote
                        .get_raw_bounded(&path, size as usize)
                        .await?
                        .ok_or_else(|| RepoErr::InvalidRemoteObject {
                            path,
                            message: format!("missing external payload {id}"),
                        })?;
                    validate_large_file_content(&id, size, &bytes)?;
                    cancellation_checkpoint()?;
                    self.write_large_file_content(&id, &bytes)?;
                    drop(bytes);
                    // Another local writer may have filled the path since it
                    // was queued. Validate the actual canonical destination,
                    // including the write-if-already-present case.
                    self.verify_cached_large_file_content(remote, &id, size)?;
                    Ok(())
                })
                .await;
            Ok::<_, RemoteErr>(result)
        })?
    }

    pub(super) fn repair_artifact_state_from_remote(
        &self,
        remote: &crate::remote::Remote,
        state: &CommitArtifactState,
        pack_cache: &mut RemoteObjectPackCache,
        fetched_objects: &mut BTreeSet<object::ObjectId>,
        fetched_external_payloads: &mut BTreeSet<object::ObjectId>,
    ) -> Result<()> {
        let oid = state.oid();
        let missing_object = match self.object_store().read(oid) {
            Ok(_) => false,
            Err(object::ObjectErr::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if missing_object {
            let object = self.fetch_remote_object(remote, oid, pack_cache)?;
            validate_artifact_object_matches_state(state, &object)?;
            fetched_objects.insert(oid.clone());
        }

        if let CommitArtifactState::LargeFile { content_hash, size, .. } = state
            && !self.large_file_content_path(content_hash).exists()
        {
            self.fetch_large_file_content(remote, content_hash, *size)?;
            fetched_external_payloads.insert(content_hash.clone());
        }

        Ok(())
    }

    pub(super) fn referenced_large_file_payloads(&self) -> Result<BTreeSet<object::ObjectId>> {
        let mut referenced = BTreeSet::new();
        for entry in self.read_index()?.entries {
            if let Some(artifact) = entry.artifact {
                collect_large_file_payload_from_artifact(&artifact, &mut referenced);
            }
        }

        let mut starts = BTreeSet::new();
        if let Some(head) = self.head_target()? {
            starts.insert(head);
        }
        for branch in self.branches()? {
            if let Some(target) = branch.target {
                starts.insert(target);
            }
        }
        for branch in self.remote_tracking_branches()? {
            starts.insert(branch.head);
        }
        for tag in self.tags()? {
            starts.insert(tag.target);
        }

        let mut seen = BTreeSet::new();
        for start in starts {
            self.collect_reachable_large_file_payloads(&start, &mut seen, &mut referenced)?;
        }
        Ok(referenced)
    }

    pub(super) fn collect_reachable_large_file_payloads(
        &self,
        start: &str,
        seen: &mut BTreeSet<String>,
        referenced: &mut BTreeSet<object::ObjectId>,
    ) -> Result<()> {
        let mut stack = vec![start.to_string()];
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let commit = self.read_commit(&id)?;
            for artifact in commit.artifacts.values() {
                collect_large_file_payload_from_artifact(artifact, referenced);
            }
            for parent in commit_parent_ids(&commit) {
                stack.push(parent);
            }
        }
        Ok(())
    }

    pub(super) fn local_large_file_payloads(&self) -> Result<Vec<RepoLargeFilePruneEntry>> {
        let root = self.file_store_dir();
        if !root.exists() {
            return Ok(Vec::new());
        }

        let mut files = Vec::new();
        for dir in fs::read_dir(&root)? {
            let dir = dir?;
            if !dir.file_type()?.is_dir() {
                continue;
            }
            let fanout = dir.file_name().to_string_lossy().into_owned();
            if fanout.len() != 2 || !fanout.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }

            for file in fs::read_dir(dir.path())? {
                let file = file?;
                if !file.file_type()?.is_file() {
                    continue;
                }
                let suffix = file.file_name().to_string_lossy().into_owned();
                if suffix.len() != 62 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    continue;
                }
                let content_hash = object::ObjectId::from_str(&format!("{fanout}{suffix}"))?;
                let size = file.metadata()?.len();
                let path = large_file_content_relative_path(&content_hash);
                files.push(RepoLargeFilePruneEntry { content_hash, size, path });
            }
        }
        Ok(files)
    }
}

pub(super) struct PreparedObjectPush {
    pub(super) commits: usize,
    pub(super) pack: Option<crate::remote::RemoteObjectPack>,
    pub(super) bundle_objects: Vec<crate::remote::RemoteBundleObject>,
}

fn queue_large_file_payload(
    payloads: &mut BTreeMap<object::ObjectId, u64>,
    id: object::ObjectId,
    size: u64,
    budget: GraphBudget,
) -> Result<()> {
    if let Some(previous) = payloads.get(&id) {
        if *previous != size {
            return Err(RepoErr::InvalidRemoteObject {
                path: id.to_string(),
                message: "external payload has conflicting sizes".into(),
            });
        }
        return Ok(());
    }
    budget.admit(payloads.len(), 1)?;
    payloads.insert(id, size);
    Ok(())
}

#[cfg(test)]
mod payload_prefetch_tests {
    use super::*;

    #[test]
    fn small_payload_collection_deduplicates_and_rejects_conflicting_sizes() {
        let root = tempfile::tempdir().unwrap();
        let repo = Repository::init(root.path()).unwrap();
        let remote = RemoteConfig::Fs {
            root: root.path().to_string_lossy().into_owned(),
        }
        .build()
        .unwrap();
        let budget = GraphBudget::new(&remote);
        let id = object::ObjectId::for_bytes(b"synthetic payload");
        let mut payloads = BTreeMap::new();
        queue_large_file_payload(&mut payloads, id.clone(), 128 * 1024, budget).unwrap();
        queue_large_file_payload(&mut payloads, id.clone(), 128 * 1024, budget).unwrap();
        assert_eq!(payloads.len(), 1);
        assert!(
            queue_large_file_payload(&mut payloads, id.clone(), 128 * 1024 + 1, budget).is_err()
        );
        assert_eq!(payloads[&id], 128 * 1024);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            with_cancellation(&cancelled, || repo
                .prefetch_large_file_payloads(&remote, payloads)),
            Err(RepoErr::Cancelled)
        ));
    }

    #[test]
    fn small_payload_download_rejects_a_corrupt_existing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let remote_directory = tempfile::tempdir().unwrap();
        let repo = Repository::init(directory.path()).unwrap();
        let remote = RemoteConfig::Fs {
            root: remote_directory.path().to_string_lossy().into_owned(),
        }
        .build()
        .unwrap();
        let body = vec![7_u8; 128 * 1024];
        let id = object::ObjectId::for_bytes(&body);
        let path = remote_directory
            .path()
            .join(large_file_content_relative_path(&id));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, &body).unwrap();
        let pending = BTreeMap::from([(id.clone(), body.len() as u64)]);
        let cached = repo.large_file_content_path(&id);
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, vec![8_u8; body.len()]).unwrap();
        assert!(
            repo.prefetch_large_file_payloads(&remote, pending.clone())
                .is_err()
        );
        assert_eq!(fs::read(&cached).unwrap(), vec![8_u8; body.len()]);
        fs::write(&cached, &body[..body.len() - 1]).unwrap();
        assert!(
            repo.prefetch_large_file_payloads(&remote, pending.clone())
                .is_err()
        );
        assert_eq!(fs::metadata(&cached).unwrap().len(), body.len() as u64 - 1);
        fs::write(&cached, &body).unwrap();
        repo.prefetch_large_file_payloads(&remote, pending).unwrap();
        assert_eq!(fs::read(&cached).unwrap(), body);
    }

    fn buffered_pack_fixture(
        objects: Vec<(object::ObjectId, Vec<u8>)>,
    ) -> (String, Vec<u8>, RemoteObjectPackCache) {
        let mut bytes = REMOTE_OBJECT_PACK_MAGIC.to_vec();
        let mut entries = Vec::new();
        for (id, body) in objects {
            entries.push(RemoteObjectPackEntry {
                id,
                offset: bytes.len() as u64,
                len: body.len() as u64,
            });
            bytes.extend_from_slice(&body);
        }
        let path = format!("{DIR_OBJECTS_PACK}/{}.pack", blake3::hash(&bytes).to_hex());
        let cache = RemoteObjectPackCache {
            indexes: Some(vec![RemoteObjectPackIndex {
                version: 1,
                pack: path.clone(),
                objects: entries,
                commits: vec![],
            }]),
            ..RemoteObjectPackCache::default()
        };
        (path, bytes, cache)
    }

    #[test]
    fn buffered_pack_import_counts_only_reached_commits_and_checks_their_closure() {
        let local = tempfile::tempdir().unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(local.path()).unwrap();
        repo.remote_add(
            "origin",
            RemoteConfig::Fs {
                root: remote_dir.path().to_string_lossy().into_owned(),
            },
        )
        .unwrap();
        let tree = object::Object::Tree(object::TreeObject::new(vec![]).unwrap());
        let tree_id = object::ObjectId::for_bytes(&tree.canonical_bytes());
        let signature = object::Signature::new("Test", "test@example.invalid", 1, "+0000");
        let commit = |tree, message: &str| {
            object::Object::Commit(object::CommitObject {
                tree,
                parents: vec![],
                author: signature.clone(),
                committer: signature.clone(),
                repo_format_version: 1,
                tables: vec![],
                path_changes: None,
                message: message.into(),
            })
        };
        let main = commit(tree_id.clone(), "reachable");
        let other = commit(
            object::ObjectId::for_bytes(b"missing tree"),
            "unrelated branch",
        );
        let main_id = object::ObjectId::for_bytes(&main.canonical_bytes());
        let other_id = object::ObjectId::for_bytes(&other.canonical_bytes());
        let (pack, bytes, mut cache) = buffered_pack_fixture(vec![
            (tree_id, tree.canonical_bytes()),
            (main_id.clone(), main.canonical_bytes()),
            (other_id.clone(), other.canonical_bytes()),
        ]);
        // Multiple admitted indexes may place entries in this same pack. All
        // portions must be imported before marking that pack as complete.
        let indexes = cache.indexes.as_mut().unwrap();
        let second = RemoteObjectPackIndex {
            version: 1,
            pack: pack.clone(),
            objects: indexes[0].objects.split_off(1),
            commits: vec![],
        };
        indexes.push(second);
        repo.import_buffered_remote_pack(&pack, &bytes, &mut cache)
            .unwrap();
        assert_eq!(cache.imported_commits.len(), 2);
        let remote = repo.remote_store("origin").unwrap();
        let boundary = fetch_boundary::FetchBoundary::default();
        assert_eq!(
            repo.fetch_commit_chain_cached(&remote, main_id.as_str(), &boundary, &mut cache)
                .unwrap(),
            (1, BTreeSet::from([main_id.to_string()]))
        );
        assert!(cache.imported_commits.contains(&other_id));
        assert!(
            repo.fetch_commit_chain_cached(&remote, other_id.as_str(), &boundary, &mut cache)
                .is_err()
        );
        assert_eq!(repo.remote_tracking_ref("origin", "main").unwrap(), None);
    }

    #[test]
    fn buffered_pack_import_rejects_malformed_objects_and_wrong_placements() {
        let directory = tempfile::tempdir().unwrap();
        let repo = Repository::init(directory.path()).unwrap();
        let malformed = b"not a canonical object".to_vec();
        let (path, bytes, mut cache) =
            buffered_pack_fixture(vec![(object::ObjectId::for_bytes(&malformed), malformed)]);
        assert!(
            repo.import_buffered_remote_pack(&path, &bytes, &mut cache)
                .is_err()
        );
        assert!(cache.imported_packs.is_empty());
        let tree = object::Object::Tree(object::TreeObject::new(vec![]).unwrap()).canonical_bytes();
        let (path, bytes, mut cache) = buffered_pack_fixture(vec![(
            object::ObjectId::for_bytes(b"different object"),
            tree,
        )]);
        assert!(matches!(
            repo.import_buffered_remote_pack(&path, &bytes, &mut cache),
            Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch { .. }))
        ));
        cache.indexes.as_mut().unwrap()[0].objects[0].offset = u64::MAX;
        assert!(matches!(
            repo.import_buffered_remote_pack(&path, &bytes, &mut cache),
            Err(RepoErr::InvalidRemoteObject { .. })
        ));
        assert!(cache.imported_packs.is_empty());
    }

    #[test]
    fn buffered_pack_extent_keeps_larger_fragment_for_prefetch_admission() {
        let tree = object::Object::Tree(object::TreeObject::new(vec![]).unwrap()).canonical_bytes();
        let (path, _, mut cache) =
            buffered_pack_fixture(vec![(object::ObjectId::for_bytes(&tree), tree)]);
        let indexes = cache.indexes.as_mut().unwrap();
        let mut smaller = indexes[0].clone();
        indexes[0].objects[0].len = 8 * 1024 * 1024;
        smaller.objects[0].len = 128;
        indexes.push(smaller);
        assert_eq!(
            remote_object_pack_extents(indexes)[path.as_str()],
            REMOTE_OBJECT_PACK_MAGIC.len() as u64 + 8 * 1024 * 1024
        );
        indexes.reverse();
        assert_eq!(
            remote_object_pack_extents(indexes)[path.as_str()],
            REMOTE_OBJECT_PACK_MAGIC.len() as u64 + 8 * 1024 * 1024
        );
    }

    #[test]
    fn completed_graph_boundary_never_reuses_an_object_in_a_different_role() {
        let directory = tempfile::tempdir().unwrap();
        let remote_directory = tempfile::tempdir().unwrap();
        let repo = Repository::init(directory.path()).unwrap();
        repo.remote_add(
            "origin",
            RemoteConfig::Fs {
                root: remote_directory.path().to_string_lossy().into_owned(),
            },
        )
        .unwrap();
        let path = directory.path().join("file.txt");
        fs::write(&path, b"verified file").unwrap();
        repo.stage_artifact_path(&path).unwrap();
        let first = repo.commit_staged("verified").unwrap();
        let mut commit = repo
            .read_commit_object(&first.id.parse().unwrap())
            .unwrap()
            .unwrap();
        let object::Object::Tree(tree) = repo.object_store().read(&commit.tree).unwrap() else {
            panic!("tree")
        };
        let file = tree.entries[0].oid.clone();
        let boundary = fetch_boundary::FetchBoundary::from_objects(BTreeMap::from([
            (first.id.parse().unwrap(), GraphRole::Commit),
            (commit.tree.clone(), GraphRole::Tree),
            (file.clone(), GraphRole::File),
        ]));
        let remote = repo.remote_store("origin").unwrap();
        commit.parents = vec![file.clone()];
        let invalid_parent = repo
            .object_store()
            .write(&object::Object::Commit(commit.clone()))
            .unwrap();
        for prepare in [false, true] {
            let result = if prepare {
                repo.fetch_graph_metadata(&remote, &invalid_parent.to_string(), &boundary)
                    .map(|_| ())
            } else {
                repo.fetch_commit_chain_with_boundary(
                    &remote,
                    &invalid_parent.to_string(),
                    &boundary,
                )
                .map(|_| ())
            };
            assert!(
                result.is_err(),
                "cached file must not satisfy a commit parent"
            );
        }
        assert!(
            repo.fetched_commit_ancestors(&invalid_parent.to_string(), &boundary)
                .is_err()
        );
        commit.parents = vec![first.id.parse().unwrap()];
        commit.tree = file;
        let invalid_tree = repo
            .object_store()
            .write(&object::Object::Commit(commit.clone()))
            .unwrap();
        assert!(
            repo.fetch_graph_metadata(&remote, &invalid_tree.to_string(), &boundary)
                .is_err()
        );
        assert!(
            repo.fetch_commit_chain_with_boundary(&remote, &invalid_tree.to_string(), &boundary)
                .is_err()
        );
        let mut invalid_tree = tree;
        invalid_tree.entries[0].mode = object::TreeEntryMode::SqliteDatabase;
        commit.tree = repo
            .object_store()
            .write(&object::Object::Tree(invalid_tree))
            .unwrap();
        let invalid_mode = repo
            .object_store()
            .write(&object::Object::Commit(commit))
            .unwrap();
        assert!(
            repo.fetch_graph_metadata(&remote, &invalid_mode.to_string(), &boundary)
                .is_err()
        );
        assert!(
            repo.fetch_commit_chain_with_boundary(&remote, &invalid_mode.to_string(), &boundary)
                .is_err()
        );
    }

    #[test]
    fn prepared_fetch_plans_deduplicated_payloads_before_download_and_keeps_refs_on_failure() {
        let source = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let writer = Repository::init(source.path()).unwrap();
        let reader = Repository::init(destination.path()).unwrap();
        for repo in [&writer, &reader] {
            repo.remote_add(
                "origin",
                RemoteConfig::Fs {
                    root: remote.path().to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        }
        for name in ["one.bin", "duplicate.bin"] {
            let path = source.path().join(name);
            fs::write(&path, vec![7u8; 1024]).unwrap();
            writer
                .stage_artifact_path_with_inline_text_threshold(&path, 4)
                .unwrap();
        }
        let large = source.path().join("large.bin");
        fs::write(&large, vec![8u8; 5 * 1024 * 1024]).unwrap();
        writer
            .stage_artifact_path_with_inline_text_threshold(&large, 4)
            .unwrap();
        let head = writer.commit_staged("files").unwrap();
        writer.push("origin", "main").unwrap();
        let payloads = writer.referenced_large_file_payloads().unwrap();
        let prepared = reader.prepare_fetch("origin", "main").unwrap();
        assert_eq!(prepared.head(), head.id);
        assert_eq!(reader.remote_tracking_ref("origin", "main").unwrap(), None);
        for id in &payloads {
            assert!(!reader.large_file_content_path(id).exists());
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let reporter = TransferProgressReporter::new(move |event| sink.lock().unwrap().push(event));
        let _scope = TransferProgressScope::enter(&reporter);
        prepared
            .plan_download(&[crate::remote::DownloadRequest {
                path: "segments/test".into(),
                range: Some(0..99),
                length: 99,
            }])
            .unwrap();
        let event = events.lock().unwrap()[0];
        assert!(event.total_is_final);
        assert_eq!(event.transferred_bytes, 0);
        assert_eq!(event.total_bytes, Some(1024 + 5 * 1024 * 1024 + 99));
        drop(prepared);
        assert_eq!(reader.remote_tracking_ref("origin", "main").unwrap(), None);
        let prepared = reader.prepare_fetch("origin", "main").unwrap();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            with_cancellation(&cancelled, || prepared.finish()),
            Err(RepoErr::Cancelled)
        ));
        assert_eq!(reader.remote_tracking_ref("origin", "main").unwrap(), None);
        // A corrupt payload must not publish the tracking ref or touch user files.
        let id = payloads.iter().next().unwrap();
        let path = remote.path().join(large_file_content_relative_path(id));
        let original = fs::read(&path).unwrap();
        fs::write(&path, vec![0u8; original.len()]).unwrap();
        assert!(
            reader
                .prepare_fetch("origin", "main")
                .unwrap()
                .finish()
                .is_err()
        );
        assert_eq!(reader.remote_tracking_ref("origin", "main").unwrap(), None);
        assert!(!destination.path().join("one.bin").exists());
        fs::write(path, original).unwrap();
        reader
            .prepare_fetch("origin", "main")
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(
            reader.remote_tracking_ref("origin", "main").unwrap(),
            Some(head.id)
        );
        let cached = reader.prepare_fetch("origin", "main").unwrap();
        cached.plan_download(&[]).unwrap();
        assert_eq!(events.lock().unwrap().last().unwrap().total_bytes, Some(0));
    }

    #[test]
    fn small_payload_prefetch_preserves_hash_checks_and_large_file_fallback() {
        let root = tempfile::tempdir().unwrap();
        let remote_root = tempfile::tempdir().unwrap();
        let repo = Repository::init(root.path()).unwrap();
        repo.remote_add(
            "origin",
            RemoteConfig::Fs {
                root: remote_root.path().to_string_lossy().into_owned(),
            },
        )
        .unwrap();
        for (name, size) in [("small.bin", 1024), ("large.bin", 5 * 1024 * 1024)] {
            let path = root.path().join(name);
            fs::write(&path, vec![7u8; size]).unwrap();
            repo.stage_artifact_path_with_inline_text_threshold(&path, 4)
                .unwrap();
        }
        let head = repo.commit_staged("payloads").unwrap();
        repo.push("origin", "main").unwrap();
        let payloads = repo.referenced_large_file_payloads().unwrap();
        for id in &payloads {
            fs::remove_file(repo.large_file_content_path(id)).unwrap();
        }
        let remote = repo.remote_store("origin").unwrap();
        let head = object::ObjectId::from_str(&head.id).unwrap();
        repo.prefetch_local_large_file_contents(
            &remote,
            &head,
            &fetch_boundary::FetchBoundary::default(),
        )
        .unwrap();
        for id in &payloads {
            let remote_path = remote_root
                .path()
                .join(large_file_content_relative_path(id));
            let size = fs::metadata(&remote_path).unwrap().len();
            assert_eq!(
                repo.large_file_content_path(id).exists(),
                size <= 4 * 1024 * 1024
            );
            if size == 1024 {
                fs::remove_file(repo.large_file_content_path(id)).unwrap();
                fs::write(&remote_path, vec![8u8; 1024]).unwrap();
                assert!(
                    repo.prefetch_local_large_file_contents(
                        &remote,
                        &head,
                        &fetch_boundary::FetchBoundary::default()
                    )
                    .is_err()
                );
                assert!(!repo.large_file_content_path(id).exists());
                fs::write(&remote_path, vec![7u8; 2048]).unwrap();
                assert!(
                    repo.prefetch_local_large_file_contents(
                        &remote,
                        &head,
                        &fetch_boundary::FetchBoundary::default()
                    )
                    .is_err()
                );
                assert!(!repo.large_file_content_path(id).exists());
            }
        }
    }

    #[test]
    fn commit_ancestors_inclusive_collects_linear_and_merge_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let repo = Repository::init(root.path()).unwrap();

        let c1 = repo.commit("c1").unwrap();
        repo.switch_new_branch("side", None).unwrap();
        let c_side = repo.commit("side").unwrap();

        repo.switch_branch("main").unwrap();
        let c2 = repo.commit("c2").unwrap();

        let merge = repo.merge_revision("side").unwrap();
        assert!(matches!(merge, MergeOutcome::Merged { .. }));
        let merge_head = repo.commit("merge side").unwrap().id;

        let ancestors = repo.commit_ancestors_inclusive(&merge_head).unwrap();
        assert!(ancestors.contains(&c1.id));
        assert!(ancestors.contains(&c2.id));
        assert!(ancestors.contains(&c_side.id));
        assert!(ancestors.contains(&merge_head));
        assert_eq!(ancestors.len(), 4);
    }
}
