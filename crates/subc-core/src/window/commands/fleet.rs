use super::{
    check_stamped, host::Host, id, interrupted, journal, read_metadata, refuse_unfinished,
    Liveness, Locked, RecordRequest, State, SystemHost, UpdateMetadata, WindowError, Windows,
};

impl Windows {
    pub fn record_begin(&self, title: &str, owner_pid: u32) -> Result<String, WindowError> {
        let mut host = SystemHost(self);
        id::validate_note(Some(title))?;
        let _lock = self.update_lock()?;
        self.installer_absent()?;
        self.refuse_begin(&host)?;
        check_stamped(&mut host, true)?;
        let mut metadata = UpdateMetadata::new(title.to_owned(), Some(host.owner(owner_pid)?));
        metadata.fleet = true;
        self.publish_begin(
            Some(title),
            super::super::sweep::sweep_time(),
            id::suffix,
            |directory| metadata.write(directory),
        )
    }

    pub fn record_current(&self) -> Result<Option<String>, WindowError> {
        self.installer_absent()?;
        let host = SystemHost(self);
        let mut current = None;
        for (snapshot, metadata) in self.open_update_rows(|owner| host.liveness(owner))? {
            if let Some(meta) = &metadata {
                if meta.fleet && meta.finished_ms.is_none() {
                    require_recording(&snapshot, meta, &host)?;
                    current.get_or_insert(snapshot.id);
                    continue;
                }
            }
            refuse_unfinished(&snapshot, metadata.as_ref(), |owner| host.liveness(owner))?;
        }
        Ok(current)
    }

    pub fn record_step(
        &self,
        id: &str,
        owner_pid: u32,
        request: RecordRequest,
    ) -> Result<usize, WindowError> {
        let mut host = SystemHost(self);
        let _lock = self.update_lock()?;
        let (mut locked, meta) = self.open_fleet(id, &mut host)?;
        require_recording(locked.snapshot(), &meta, &host)?;
        self.record_locked(&mut locked, owner_pid, request, &mut host)
    }

    pub fn record_done(&self, id: &str, owner_pid: u32, index: usize) -> Result<(), WindowError> {
        let mut host = SystemHost(self);
        let _lock = self.update_lock()?;
        let (mut locked, meta) = self.open_fleet(id, &mut host)?;
        require_recording(locked.snapshot(), &meta, &host)?;
        self.done_locked(&mut locked, owner_pid, index, &mut host)
    }

    pub fn record_end(&self, id: &str) -> Result<(), WindowError> {
        let mut host = SystemHost(self);
        let _lock = self.update_lock()?;
        let (locked, mut meta) = self.open_fleet(id, &mut host)?;
        if meta.finished_ms.is_some() {
            return Ok(());
        }
        require_recording(locked.snapshot(), &meta, &host)?;
        super::require_idle(locked.snapshot(), &host)?;
        check_stamped(&mut host, false)?;
        meta.modules = super::super::sweep::journal_modules(locked.snapshot());
        meta.finished_ms = Some(super::super::sweep::sweep_time());
        meta.write(locked.directory()).map_err(WindowError::failed)
    }

    fn open_fleet(
        &self,
        id: &str,
        host: &mut impl Host,
    ) -> Result<(Locked, UpdateMetadata), WindowError> {
        journal::dir(&self.root, id)?;
        let locked = self.open_command(id, host)?;
        let meta = read_metadata(locked.directory(), locked.snapshot())?
            .filter(|meta| meta.fleet)
            .ok_or_else(|| format!("update {id} is not a fleet record"))?;
        Ok((locked, meta))
    }
}

fn require_recording(
    snapshot: &journal::Snapshot,
    meta: &UpdateMetadata,
    host: &impl Host,
) -> Result<(), WindowError> {
    let title = meta.title.escape_debug();
    if meta.finished_ms.is_some() {
        return Err(format!("update {title} already finished").into());
    }
    let state = snapshot.state(|owner| host.liveness(owner));
    if state != State::Open {
        if !state.terminal() {
            refuse_unfinished(snapshot, Some(meta), |owner| host.liveness(owner))?;
        }
        return Err(super::state_error(snapshot, state, host));
    }
    match meta.owner.as_ref().map(|owner| host.liveness(owner)) {
        Some(Liveness::Alive) => Ok(()),
        Some(Liveness::Unreadable) => Err(format!("update {title} is being recorded, but its owner can't be confirmed; wait for it to finish").into()),
        _ => Err(interrupted(&title).into()),
    }
}
