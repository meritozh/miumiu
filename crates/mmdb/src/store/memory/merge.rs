//! A proposal pins the live revisions it would replace. Confirmation alone
//! archives members. A purge follows only links owned by a live replacement.
use super::*;

impl ReadView {
    /// Read the members and their current validity from one snapshot.
    pub fn merge_basis(&self, memory: &Memory) -> Result<Vec<(Memory, bool)>> {
        let mut basis = Vec::with_capacity(memory.merges.len());
        for member_ref in &memory.merges {
            let Some(member) = self.memory(member_ref.id)? else {
                continue;
            };
            let current = member_ref.holds(&member);
            basis.push((member, current));
        }
        Ok(basis)
    }
}

impl Writer<'_> {
    pub(super) fn unmerge(&mut self, tx: &mut Tx<'_>, fact: Fact) -> Result<Memory> {
        if fact.item.tier.owner().is_none() || fact.item.merges.is_empty() {
            return Err(StoreError::Invalid("only a confirmed merge can be undone"));
        }
        let restored = self.storage.restore_members(
            tx,
            &fact.item,
            self.cursor,
            &BTreeSet::new(),
            &mut self.events,
        )?;
        if !restored.is_empty() {
            self.storage.fence_merge(tx, &restored);
        }
        self.forget(tx, fact, Why::Unmerged)
    }

    fn pinned(&self, tx: &Tx<'_>, basis: &MergeBasis) -> Result<Option<Fact>> {
        let fact: Option<Fact> = get(tx, &self.storage.spaces.facts, basis.id.as_bytes())?;
        Ok(fact.filter(|f| basis.holds(&f.item)))
    }

    pub(super) fn confirm_members(&self, tx: &Tx<'_>, item: &Memory) -> Result<Vec<Fact>> {
        item.merges
            .iter()
            .map(|basis| self.pinned(tx, basis)?.ok_or(StoreError::MergeOutdated))
            .collect()
    }

    pub(super) fn merge_target(
        &self,
        tx: &Tx<'_>,
        session: SessionId,
        project: Option<&str>,
        merges: &[MergeBasis],
    ) -> Result<Option<Target>> {
        if !(1..=MAX_MERGED_MEMORIES).contains(&merges.len()) {
            return Err(StoreError::Invalid("invalid merge size"));
        }
        let mut ids = BTreeSet::new();
        let mut members = Vec::with_capacity(merges.len());
        for basis in merges {
            let fact = self
                .pinned(tx, basis)?
                .ok_or(StoreError::Invalid("invalid merge basis"))?;
            if !ids.insert(basis.id)
                || fact.cursor == self.cursor
                || !fact.item.scope.visible_in(project)
            {
                return Err(StoreError::Invalid("ineligible merge member"));
            }
            members.push(fact);
        }
        let class = members[0].item.class;
        let scope = members[0].item.scope.clone();
        if members
            .iter()
            .any(|f| f.item.class != class || f.item.scope != scope)
        {
            return Err(StoreError::Invalid(
                "merge members differ in class or scope",
            ));
        }
        if members.iter().any(Fact::pending_merge) {
            return Ok(None);
        }
        if members.len() == 1 && members[0].item.tier.owner().is_none() {
            return Err(StoreError::Invalid("update a single proposal instead"));
        }
        let tool_evidence = members.iter().any(|f| f.tool_evidence);
        // The model read this window even if it supplied no citations.
        let mut lineage = BTreeSet::from([session]);
        for member in members {
            lineage.extend(member.lineage);
        }
        Ok(Some(Target::Merge {
            merges: merges.to_vec(),
            class,
            scope,
            lineage,
            tool_evidence,
        }))
    }
}

impl Storage {
    // Fixed-width identity/revision pairs make the digest independent of
    // member order and proposed wording. A later edit creates a new basis.
    pub(super) fn merge_fence_key(&self, members: &[MergeBasis]) -> Vec<u8> {
        let mut sorted = members.to_vec();
        sorted.sort_unstable_by_key(|m| (m.id, m.revision));
        let mut digest = blake3::Hasher::new_keyed(&self.identity.digest_key);
        for member in sorted {
            digest.update(member.id.as_bytes());
            digest.update(&member.revision.to_be_bytes());
        }
        [b"merge-fence/".as_slice(), digest.finalize().as_bytes()].concat()
    }

    pub(super) fn fence_merge(&self, tx: &mut Tx<'_>, members: &[MergeBasis]) {
        tx.insert(&self.spaces.meta, self.merge_fence_key(members), []);
    }

    /// Walk through purged intermediate replacements without reviving them.
    /// An independently forgotten merge never starts a walk. Supersession
    /// edges always lead to older facts, so arbitrarily deep chains are safe.
    pub(super) fn restore_members(
        &self,
        tx: &mut Tx<'_>,
        merge: &Memory,
        cursor: CommitCursor,
        purged: &BTreeSet<Uuid>,
        events: &mut Vec<MemoryEvent>,
    ) -> Result<Vec<MergeBasis>> {
        let mut pending = vec![(merge.id, merge.merges.clone())];
        let mut restored = Vec::new();
        while let Some((replacement, members)) = pending.pop() {
            for basis in members {
                let mut fact: Fact = get(tx, &self.spaces.facts, basis.id.as_bytes())?
                    .ok_or(StoreError::Corrupt("missing merged memory"))?;
                if fact.superseded_by != Some(replacement) {
                    continue;
                }
                if purged.contains(&basis.id) {
                    pending.push((basis.id, fact.item.merges));
                    continue;
                }
                fact.superseded_by = None;
                fact.item.forgotten = false;
                let item = self.persist(tx, fact, cursor)?;
                events.push(MemoryEvent::Restored {
                    fact: item.id,
                    revision: item.revision,
                });
                restored.push(MergeBasis {
                    id: item.id,
                    revision: item.revision,
                });
            }
        }
        Ok(restored)
    }
}
