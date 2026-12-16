#[cfg(not(nanocode_gates_only))]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(not(nanocode_gates_only))]
use std::sync::Arc;

#[cfg(not(nanocode_gates_only))]
use nanocode_gatelog::formats::{CELLS_SLOT_VERSION, CELLS_VERSION};
#[cfg(not(nanocode_gates_only))]
use nanocode_gatelog::{GateStore, Hash, Session};
#[cfg(not(nanocode_gates_only))]
use nanocode_sync::{Actor, Atom};
#[cfg(not(nanocode_gates_only))]
use nanocode_tool_host::code_mode::{
    CellJournal, CellJournalHeader, CellJournalSink, CellJournalUpdate,
};
#[cfg(not(nanocode_gates_only))]
use nanocode_tool_host::embedded::HostFuture;
#[cfg(not(nanocode_gates_only))]
use serde::{Deserialize, Serialize};

#[cfg(not(nanocode_gates_only))]
mod pages;

pub const CELL_TOOLS: [&str; 2] = ["exec", "wait"];

#[must_use]
pub fn replayed(tool: &str) -> bool {
    CELL_TOOLS.contains(&tool) && !crate::sim::mutated(crate::sim::Mutation::CellsRedispatched)
}
#[cfg(not(nanocode_gates_only))]
#[derive(Default)]
pub struct Cells {
    cells: BTreeMap<u64, Vec<CellJournalUpdate>>,
    stored: Option<String>,
    /// The slot of each current stored value, once placed.
    current: Option<Placed>,
    /// The slots of each cell header's script, tools and stored values, once
    /// placed.
    refs: BTreeMap<u64, Refs>,
    /// The digest of the value in each slot this writer read or wrote.
    known: BTreeMap<String, BTreeMap<u32, Hash>>,
    /// The slots the written rows name, which no other value may take.
    held: BTreeMap<String, BTreeSet<u32>>,
    /// Slot rows to write before the rows that name them.
    pending: Vec<(String, u32, String)>,
    /// The pending slots whose row this writer neither read nor wrote, which
    /// may already hold the value when a reopened session places it again.
    unverified: BTreeSet<(String, u32)>,
    forgotten: BTreeMap<u64, Refs>,
    fresh: bool,
    pages: pages::Pages,
}

#[cfg(not(nanocode_gates_only))]
type Slots = BTreeMap<String, u32>;

/// The slot names of a cell header's script and tools, which stay the same
/// while the cell runs and are mostly the same across cells.
#[cfg(not(nanocode_gates_only))]
const SCRIPT: &str = "\0script";
#[cfg(not(nanocode_gates_only))]
const TOOLS: &str = "\0tools";

/// The slots a cell header names instead of holding its script, tools and
/// stored values.
#[cfg(not(nanocode_gates_only))]
#[derive(Clone, Default, Serialize, Deserialize)]
struct Refs {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    stored: Slots,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    script: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<u32>,
}

#[cfg(not(nanocode_gates_only))]
impl Refs {
    fn named(&self) -> impl Iterator<Item = (&str, u32)> {
        self.stored
            .iter()
            .map(|(name, slot)| (name.as_str(), *slot))
            .chain(self.script.map(|slot| (SCRIPT, slot)))
            .chain(self.tools.map(|slot| (TOOLS, slot)))
    }
}

/// The stored row of format 2: the slot of each stored value, or the stored
/// text itself when it is no JSON object of values.
#[cfg(not(nanocode_gates_only))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Placed {
    Slots(Slots),
    Text(String),
}

/// The session whose cells row holds another session's stored Code Mode
/// value slots.
#[cfg(not(nanocode_gates_only))]
#[must_use]
pub fn stored_session(session_id: &str) -> Session {
    Session::new(["\0stored\0", session_id].concat())
}

/// The session whose cells row holds one slot of a stored Code Mode value.
#[cfg(not(nanocode_gates_only))]
fn slot_session(session_id: &str, name: &str, slot: u32) -> Session {
    use std::fmt::Write as _;
    let digest = nanocode_gatelog::hash(name.as_bytes());
    let mut id = String::with_capacity(session_id.len() + 52);
    id.push_str("\0stored\0");
    id.push_str(session_id);
    let _ = write!(id, "\0{slot}\0");
    for byte in &digest[..16] {
        let _ = write!(id, "{byte:02x}");
    }
    Session::new(id)
}

#[cfg(not(nanocode_gates_only))]
fn versioned(json: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + json.len());
    body.push(CELLS_SLOT_VERSION);
    body.extend_from_slice(json);
    body
}

#[cfg(not(nanocode_gates_only))]
fn unversioned(body: &[u8], what: &str) -> Result<Vec<u8>, String> {
    match body.split_first() {
        Some((&CELLS_SLOT_VERSION, rest)) => Ok(rest.to_vec()),
        Some((version, _)) => Err(format!(
            "{what} is version {version}, not {CELLS_SLOT_VERSION}"
        )),
        None => Err(format!("{what} is empty")),
    }
}

#[cfg(not(nanocode_gates_only))]
fn header_mut(
    cells: &mut BTreeMap<u64, Vec<CellJournalUpdate>>,
    id: u64,
) -> Option<&mut CellJournalHeader> {
    cells
        .get_mut(&id)
        .and_then(|updates| updates.first_mut())
        .and_then(|update| update.header.as_mut())
}

#[cfg(not(nanocode_gates_only))]
impl Cells {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.refs.is_empty() && self.stored.is_none()
    }

    pub fn encode(&mut self) -> Result<Vec<u8>, String> {
        self.pages.encode(&self.refs, &self.cells)
    }

    fn stage(
        &mut self,
        session: &Session,
        writes: &mut Vec<(Session, Vec<u8>)>,
    ) -> Result<Vec<u8>, String> {
        let unplaced: Vec<u64> = self
            .cells
            .iter()
            .filter(|(id, updates)| {
                !self.refs.contains_key(id)
                    && updates
                        .first()
                        .is_some_and(|update| update.header.is_some())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in unplaced {
            let Some(header) = header_mut(&mut self.cells, id) else {
                continue;
            };
            let script =
                serde_json::to_string(&header.script).map_err(|error| error.to_string())?;
            let tools = serde_json::to_string(&header.tools).map_err(|error| error.to_string())?;
            let values: Vec<(String, String)> = header
                .stored
                .iter()
                .map(|(name, value)| {
                    serde_json::to_string(value)
                        .map(|text| (name.clone(), text))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<_, _>>()?;
            let mut refs = Refs {
                script: Some(self.place(SCRIPT, script)),
                tools: Some(self.place(TOOLS, tools)),
                ..Refs::default()
            };
            for (name, text) in values {
                let slot = self.place(&name, text);
                refs.stored.insert(name, slot);
            }
            self.refs.insert(id, refs);
        }
        let mut taken = Vec::with_capacity(self.refs.len());
        for id in self.refs.keys() {
            if let Some(header) = header_mut(&mut self.cells, *id) {
                taken.push((
                    *id,
                    std::mem::take(&mut header.stored),
                    std::mem::take(&mut header.script),
                    std::mem::replace(&mut header.tools, Arc::from([])),
                ));
            }
        }
        let encoded = self
            .pages
            .stage(session, &self.cells, writes)
            .and_then(|()| self.encode());
        for (id, stored, script, tools) in taken {
            if let Some(header) = header_mut(&mut self.cells, id) {
                header.stored = stored;
                header.script = script;
                header.tools = tools;
            }
        }
        encoded
    }

    /// The stored row of format 2, placing the current values in slots, or
    /// None while the session has no stored values.
    fn encode_stored(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some(stored) = self.stored.clone() else {
            return Ok(None);
        };
        let placed = match serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&stored) {
            Ok(values) => {
                let mut slots = Slots::new();
                for (name, value) in values {
                    let text = serde_json::to_string(&value).map_err(|error| error.to_string())?;
                    let slot = self.place(&name, text);
                    slots.insert(name, slot);
                }
                Placed::Slots(slots)
            }
            Err(_) => Placed::Text(stored),
        };
        let json = serde_json::to_vec(&placed).map_err(|error| error.to_string())?;
        self.current = Some(placed);
        Ok(Some(versioned(&json)))
    }

    /// The slot holding `text` for `name`: one that already holds it, or the
    /// lowest slot no row names, queued to be written.
    fn place(&mut self, name: &str, text: String) -> u32 {
        let digest = nanocode_gatelog::hash(text.as_bytes());
        if let Some(slot) = self.known.get(name).and_then(|slots| {
            slots
                .iter()
                .find(|(_, known)| **known == digest)
                .map(|(slot, _)| *slot)
        }) {
            return slot;
        }
        let mut busy: BTreeSet<u32> = self.held.get(name).cloned().unwrap_or_default();
        if let Some(Placed::Slots(slots)) = &self.current {
            busy.extend(slots.get(name));
        }
        for refs in self.refs.values() {
            busy.extend(
                refs.named()
                    .filter(|(named, _)| *named == name)
                    .map(|(_, slot)| slot),
            );
        }
        busy.extend(
            self.pending
                .iter()
                .filter(|(pending, _, _)| pending == name)
                .map(|(_, slot, _)| *slot),
        );
        let slot = (0..).find(|slot| !busy.contains(slot)).unwrap_or(u32::MAX);
        if self
            .known
            .entry(name.to_owned())
            .or_default()
            .insert(slot, digest)
            .is_none()
            && !self.fresh
        {
            self.unverified.insert((name.to_owned(), slot));
        }
        self.pending.push((name.to_owned(), slot, text));
        slot
    }

    /// Records that the written rows name exactly the slots placed now.
    fn hold(&mut self) {
        let mut held: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        if let Some(Placed::Slots(slots)) = &self.current {
            for (name, slot) in slots {
                held.entry(name.clone()).or_default().insert(*slot);
            }
        }
        for refs in self.refs.values().chain(self.forgotten.values()) {
            for (name, slot) in refs.named() {
                held.entry(name.to_owned()).or_default().insert(slot);
            }
        }
        self.held = held;
    }

    pub fn decode(body: &[u8]) -> Result<Self, String> {
        match body.split_first() {
            Some((&CELLS_VERSION, json)) => pages::decode(json),
            Some((version, _)) => Err(format!(
                "Code Mode cell journals are version {version}, expected {CELLS_VERSION}"
            )),
            None => Err("a Code Mode cell journal body is empty".to_owned()),
        }
    }

    /// Reads the stored row and every slot the rows name, filling the cell
    /// headers and the current stored values.
    async fn fill<S: GateStore + ?Sized>(
        &mut self,
        store: &S,
        session_id: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(), String> {
        self.current = match body {
            None => None,
            Some(body) => Some(
                serde_json::from_slice(&unversioned(&body, "a stored Code Mode values row")?)
                    .map_err(|error| error.to_string())?,
            ),
        };
        let mut named: BTreeSet<(String, u32)> = BTreeSet::new();
        if let Some(Placed::Slots(slots)) = &self.current {
            named.extend(slots.iter().map(|(name, slot)| (name.clone(), *slot)));
        }
        for refs in self.refs.values() {
            named.extend(refs.named().map(|(name, slot)| (name.to_owned(), slot)));
        }
        let mut values: BTreeMap<(String, u32), serde_json::Value> = BTreeMap::new();
        let sessions: Vec<Session> = named
            .iter()
            .map(|(name, slot)| slot_session(session_id, name, *slot))
            .collect();
        let bodies = self
            .pages
            .load(store, session_id, sessions, &mut self.cells)
            .await?;
        for ((name, slot), body) in named.into_iter().zip(bodies) {
            let Some(body) = body else {
                return Err(format!(
                    "Code Mode cell journals name stored value {name:?} in slot {slot}, which holds no row"
                ));
            };
            let text = unversioned(&body, "a stored Code Mode value slot")?;
            self.known
                .entry(name.clone())
                .or_default()
                .insert(slot, nanocode_gatelog::hash(&text));
            values.insert(
                (name, slot),
                serde_json::from_slice(&text).map_err(|error| error.to_string())?,
            );
        }
        let gather = |slots: &Slots| -> BTreeMap<String, serde_json::Value> {
            slots
                .iter()
                .filter_map(|(name, slot)| {
                    values
                        .get(&(name.clone(), *slot))
                        .map(|value| (name.clone(), value.clone()))
                })
                .collect()
        };
        let part = |name: &str, slot: Option<u32>| -> Result<Option<serde_json::Value>, String> {
            slot.map(|slot| {
                values
                    .get(&(name.to_owned(), slot))
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "a Code Mode cell header names {name:?} slot {slot}, which was not read"
                        )
                    })
            })
            .transpose()
        };
        let ids: Vec<u64> = self.refs.keys().copied().collect();
        for id in ids {
            let refs = &self.refs[&id];
            let stored = gather(&refs.stored);
            let script = part(SCRIPT, refs.script)?;
            let tools = part(TOOLS, refs.tools)?;
            if let Some(header) = header_mut(&mut self.cells, id) {
                header.stored = stored;
                if let Some(script) = script {
                    header.script =
                        serde_json::from_value(script).map_err(|error| error.to_string())?;
                }
                if let Some(tools) = tools {
                    header.tools =
                        serde_json::from_value(tools).map_err(|error| error.to_string())?;
                }
            }
        }
        self.stored = match &self.current {
            None => None,
            Some(Placed::Text(text)) => Some(text.clone()),
            Some(Placed::Slots(slots)) => {
                Some(serde_json::to_string(&gather(slots)).map_err(|error| error.to_string())?)
            }
        };
        self.hold();
        Ok(())
    }

    /// Writes the session's rows: slots first, then the stored row, then the
    /// journals row, so no row names a slot that was not written.
    pub async fn put<S: GateStore + ?Sized>(
        &mut self,
        store: &S,
        session: &Session,
    ) -> Result<(), String> {
        persist(
            store,
            session,
            &stored_session(session.id()),
            self,
            Write::Both,
        )
        .await
    }

    pub(crate) fn calls(&self) -> HashSet<String> {
        self.pages.calls()
    }

    fn journals(&self) -> Vec<CellJournal> {
        self.cells
            .values()
            .filter_map(|updates| CellJournal::fold(updates.iter().cloned()))
            .collect()
    }

    fn save(&mut self, update: CellJournalUpdate) -> Result<(), String> {
        if update.header.is_some() {
            let id = update.cell_id;
            self.pages.retire(id);
            self.cells.insert(id, vec![update]);
            self.refs.remove(&id);
            return Ok(());
        }
        let Some(updates) = self.cells.get_mut(&update.cell_id) else {
            return Err(format!(
                "cell {} has no journal to continue",
                update.cell_id
            ));
        };
        updates.push(update);
        Ok(())
    }

    fn forget(&mut self, cell_id: u64) -> Write {
        self.pages.retire(cell_id);
        let refs = self.refs.remove(&cell_id);
        let Some(updates) = self.cells.remove(&cell_id) else {
            return Write::None;
        };
        if !updates.iter().any(|update| update.finished) {
            return Write::Journals;
        }
        if let Some(refs) = refs {
            self.forgotten.insert(cell_id, refs);
        }
        Write::None
    }
}
#[cfg(not(nanocode_gates_only))]
enum Write {
    None,
    Journals,
    Stored,
    Both,
}

#[cfg(not(nanocode_gates_only))]
#[derive(Default)]
enum Held {
    #[default]
    Unread,
    Lost(BTreeSet<u64>),
    Read(Cells),
}

#[cfg(not(nanocode_gates_only))]
type Gates = Arc<dyn GateStore + Send + Sync>;

#[cfg(not(nanocode_gates_only))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Async,
    Sync,
}

#[cfg(not(nanocode_gates_only))]
pub struct GateCells {
    store: Gates,
    async_sessions: Arc<Atom<HashMap<String, Actor<Held>>>>,
    sync_sessions: Arc<Atom<HashMap<String, Arc<nanocode_sync::Slot<Held>>>>>,
    mode: Mode,
}

#[cfg(not(nanocode_gates_only))]
impl GateCells {
    /// Create a GateCells that processes jobs on a tokio Actor task.
    #[must_use]
    pub fn new(store: Gates) -> Arc<Self> {
        Self::create(store, Mode::Async)
    }

    /// Create a GateCells that processes jobs synchronously in the calling
    /// future, for sim executors whose drive() cannot pump Actor tasks.
    #[must_use]
    pub fn new_sync(store: Gates) -> Arc<Self> {
        Self::create(store, Mode::Sync)
    }

    fn create(store: Gates, mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            store,
            async_sessions: Arc::default(),
            sync_sessions: Arc::default(),
            mode,
        })
    }

    fn session_async(&self, session_id: &str) -> Result<Actor<Held>, String> {
        let running = |sessions: &HashMap<String, Actor<Held>>| {
            sessions
                .get(session_id)
                .filter(|session| !session.is_stopped())
                .cloned()
        };
        if let Some(session) = self.async_sessions.read(running) {
            return Ok(session);
        }
        let spawned = Actor::spawn(Held::Unread).map_err(|error| error.to_string())?;
        Ok(self.async_sessions.update(|sessions| {
            running(sessions).unwrap_or_else(|| {
                let actor = spawned.clone();
                sessions.insert(session_id.to_owned(), spawned.clone());
                actor
            })
        }))
    }

    fn session_sync(&self, session_id: &str) -> Arc<nanocode_sync::Slot<Held>> {
        let existing = |sessions: &HashMap<String, Arc<nanocode_sync::Slot<Held>>>| {
            sessions.get(session_id).cloned()
        };
        if let Some(slot) = self.sync_sessions.read(existing) {
            return slot;
        }
        let created = Arc::new(nanocode_sync::Slot::new(Some(Held::Unread)));
        self.sync_sessions.update(|sessions| {
            existing(sessions).unwrap_or_else(|| {
                let slot = Arc::clone(&created);
                sessions.insert(session_id.to_owned(), created.clone());
                slot
            })
        })
    }

    fn with<R: Send + 'static>(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut Cells) -> Result<(R, Write), String> + Send + 'static,
    ) -> HostFuture<'static, Result<R, String>> {
        match self.mode {
            Mode::Async => self.with_async(session_id, change),
            Mode::Sync => self.with_sync(session_id, change),
        }
    }

    fn with_async<R: Send + 'static>(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut Cells) -> Result<(R, Write), String> + Send + 'static,
    ) -> HostFuture<'static, Result<R, String>> {
        let store = Arc::clone(&self.store);
        let session = self.session_async(session_id);
        let id = Session::new(session_id);
        Box::pin(async move {
            let ran = session?.run(move |held| Box::pin(apply_change(store, id, held, change)));
            ran.await.map_err(|stopped| stopped.to_string())?
        })
    }

    fn with_sync<R: Send + 'static>(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut Cells) -> Result<(R, Write), String> + Send + 'static,
    ) -> HostFuture<'static, Result<R, String>> {
        let store = Arc::clone(&self.store);
        let slot = self.session_sync(session_id);
        let id = Session::new(session_id);
        Box::pin(async move {
            let mut held = slot.take().unwrap_or(Held::Unread);
            let answer = apply_change(store, id, &mut held, change).await;
            slot.put(held);
            answer
        })
    }
}

/// The job both the Actor (async) and Slot (sync) paths run, so sims that
/// exercise GateCells through new_sync test the read, change and persist
/// sequence production runs through the Actor in new().
#[cfg(not(nanocode_gates_only))]
async fn apply_change<R>(
    store: Gates,
    id: Session,
    held: &mut Held,
    change: impl FnOnce(&mut Cells) -> Result<(R, Write), String>,
) -> Result<R, String> {
    let stored_id = stored_session(id.id());
    if !matches!(held, Held::Read(_)) {
        let mut cells = read(&*store, &id, &stored_id).await?;
        if let Held::Lost(forgotten) = held {
            for cell_id in std::mem::take(forgotten) {
                cells.forget(cell_id);
            }
        }
        *held = Held::Read(cells);
    }
    let Held::Read(cells) = held else {
        return Err("Code Mode cell journals were not read".to_owned());
    };
    let (answer, write) = change(cells)?;
    if let Err(error) = persist(&*store, &id, &stored_id, cells, write).await {
        let forgotten = std::mem::take(&mut cells.forgotten).into_keys().collect();
        *held = Held::Lost(forgotten);
        return Err(error);
    }
    Ok(answer)
}

#[cfg(not(nanocode_gates_only))]
async fn read<S: GateStore + ?Sized>(
    store: &S,
    id: &Session,
    stored_id: &Session,
) -> Result<Cells, String> {
    let mut rows = cells_many(store, &[id.clone(), stored_id.clone()])
        .await?
        .into_iter();
    let (read, stored) = (rows.next().flatten(), rows.next().flatten());
    let mut cells = match read {
        Some(body) => Cells::decode(&body)?,
        None => Cells {
            fresh: stored.is_none(),
            ..Cells::default()
        },
    };
    cells.fill(store, id.id(), stored).await?;
    Ok(cells)
}

#[cfg(not(nanocode_gates_only))]
async fn cells_many<S: GateStore + ?Sized>(
    store: &S,
    sessions: &[Session],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    if crate::sim::mutated(crate::sim::Mutation::CellSlotsReadEach) {
        let mut bodies = Vec::with_capacity(sessions.len());
        for session in sessions {
            bodies.push(store.cells(session).await.map_err(|error| error.to_string())?);
        }
        return Ok(bodies);
    }
    store
        .cells_many(sessions)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(not(nanocode_gates_only))]
async fn persist<S: GateStore + ?Sized>(
    store: &S,
    id: &Session,
    stored_id: &Session,
    cells: &mut Cells,
    write: Write,
) -> Result<(), String> {
    if matches!(write, Write::None) {
        return Ok(());
    }
    let journals = matches!(write, Write::Journals | Write::Both);
    let stored = matches!(write, Write::Stored | Write::Both);
    let stored = if stored { cells.encode_stored()? } else { None };
    let mut pages = Vec::new();
    let journals = if journals {
        Some(cells.stage(id, &mut pages)?)
    } else {
        None
    };
    let pending: Vec<(Session, Vec<u8>, bool)> = std::mem::take(&mut cells.pending)
        .into_iter()
        .map(|(name, slot, text)| {
            let session = slot_session(id.id(), &name, slot);
            let unverified = cells.unverified.remove(&(name, slot));
            (session, versioned(text.as_bytes()), unverified)
        })
        .collect();
    let checked: Vec<Session> = pending
        .iter()
        .filter(|(_, _, unverified)| *unverified)
        .map(|(session, _, _)| session.clone())
        .collect();
    let mut found = if checked.is_empty() {
        Vec::new()
    } else {
        cells_many(store, &checked).await?
    }
    .into_iter();
    let mut owned: Vec<(Session, Vec<u8>)> = Vec::with_capacity(pending.len() + 2);
    for (session, body, unverified) in pending {
        if unverified && found.next().flatten().is_some_and(|stored| stored == body) {
            continue;
        }
        owned.push((session, body));
    }
    if let Some(body) = stored {
        owned.push((stored_id.clone(), body));
    }
    owned.extend(pages);
    let wrote_journals = journals.is_some();
    if let Some(body) = journals {
        owned.push((id.clone(), body));
    }
    match owned.as_slice() {
        [] => {}
        [(session, body)] => {
            store
                .put_cells(session, body)
                .await
                .map_err(|error| error.to_string())?;
        }
        many => {
            let batch: Vec<(&Session, &[u8])> = many
                .iter()
                .map(|(session, body)| (session, body.as_slice()))
                .collect();
            store
                .put_cells_many(&batch)
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    if wrote_journals {
        cells.forgotten.clear();
    }
    cells.hold();
    Ok(())
}

#[cfg(not(nanocode_gates_only))]
impl CellJournalSink for GateCells {
    fn save(&self, update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        let session_id = update.session_id.clone();
        self.with(&session_id, move |cells| {
            cells.save(update).map(|()| ((), Write::Journals))
        })
    }

    fn forget(&self, session_id: &str, cell_id: u64) -> HostFuture<'static, ()> {
        let forgotten = self.with(session_id, move |cells| Ok(((), cells.forget(cell_id))));
        Box::pin(async move {
            if let Err(error) = forgotten.await {
                nanocode_trace::warn!(cell_id, %error, "a Code Mode cell journal could not be forgotten");
            }
        })
    }

    fn load(&self, session_id: &str) -> HostFuture<'static, Result<Vec<CellJournal>, String>> {
        self.with(session_id, |cells| Ok((cells.journals(), Write::None)))
    }

    fn save_stored(
        &self,
        session_id: &str,
        stored: String,
    ) -> HostFuture<'static, Result<(), String>> {
        self.with(session_id, move |cells| {
            let changed = cells.stored.as_deref() != Some(stored.as_str());
            cells.stored = Some(stored);
            Ok(((), if changed { Write::Stored } else { Write::None }))
        })
    }

    fn load_stored(&self, session_id: &str) -> HostFuture<'static, Result<Option<String>, String>> {
        self.with(session_id, |cells| Ok((cells.stored.clone(), Write::None)))
    }
}
