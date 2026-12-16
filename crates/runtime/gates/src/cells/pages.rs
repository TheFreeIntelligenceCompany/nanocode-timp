use super::*;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
struct Head {
    lane: u64,
    count: usize,
    digest: Hash,
    origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observer: Option<String>,
}

#[derive(Default)]
pub(super) struct Pages {
    heads: BTreeMap<u64, Head>,
    retired: BTreeSet<u64>,
}

fn key(id: &str, lane: u64, offset: usize) -> Session {
    Session::new(format!("\0journal\0{lane}\0{offset}\0{id}"))
}

impl Head {
    fn push(&mut self, update: &CellJournalUpdate, body: &[u8]) {
        if let Some(header) = &update.header {
            self.origin.clone_from(&header.origin_call_id);
        }
        if update.observer_call_id.is_some() {
            self.observer.clone_from(&update.observer_call_id);
        }
        self.digest = nanocode_gatelog::hash(&[self.digest, nanocode_gatelog::hash(body)].concat());
        self.count += 1;
    }
}

type Updates = BTreeMap<u64, Vec<CellJournalUpdate>>;
type SlotsByCell = BTreeMap<u64, Refs>;

impl Pages {
    pub(super) fn calls(&self) -> HashSet<String> {
        self.heads
            .values()
            .flat_map(|h| std::iter::once(h.origin.clone()).chain(h.observer.clone()))
            .collect()
    }

    pub(super) fn retire(&mut self, id: u64) {
        if let Some(head) = self.heads.remove(&id) {
            self.retired.insert(head.lane);
        }
    }

    pub(super) fn stage(
        &mut self,
        session: &Session,
        cells: &Updates,
        writes: &mut Vec<(Session, Vec<u8>)>,
    ) -> Result<(), String> {
        let mut busy = self.retired.clone();
        busy.extend(self.heads.values().map(|head| head.lane));
        for (&id, updates) in cells {
            let head = self.heads.entry(id).or_insert_with(|| {
                let lane = (0..)
                    .find(|lane| busy.insert(*lane))
                    .expect("a free journal lane");
                Head {
                    lane,
                    ..Head::default()
                }
            });
            if crate::sim::mutated(crate::sim::Mutation::CellPrefixRewritten) {
                *head = Head {
                    lane: head.lane,
                    ..Head::default()
                };
            }
            for update in &updates[head.count..] {
                let bytes = serde_json::to_vec(update).map_err(|error| error.to_string())?;
                let row = key(session.id(), head.lane, head.count);
                head.push(update, &bytes);
                writes.push((row, bytes));
            }
        }
        self.retired.clear();
        Ok(())
    }

    pub(super) fn encode(&self, slots: &SlotsByCell, cells: &Updates) -> Result<Vec<u8>, String> {
        if self.heads.keys().ne(slots.keys())
            || (!cells.is_empty() && self.heads.keys().ne(cells.keys()))
        {
            return Err("cell journals must be stored before encoding their index".into());
        }
        let mut body = vec![CELLS_VERSION];
        serde_json::to_writer(&mut body, &(&self.heads, slots)).map_err(|e| e.to_string())?;
        Ok(body)
    }

    pub(super) async fn load<S: GateStore + ?Sized>(
        &self,
        store: &S,
        session: &str,
        slots: Vec<Session>,
        cells: &mut Updates,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        let mut keys = self
            .heads
            .values()
            .flat_map(|head| (0..head.count).map(move |i| key(session, head.lane, i)));
        let mut batch = slots;
        let slot_count = batch.len();
        batch.extend(keys.by_ref().take(crate::facts::DIGEST_PAGE));
        let mut values = cells_many(store, &batch).await?;
        if values.len() != batch.len() {
            return Err("incomplete journal batch".into());
        }
        let mut rows = values.split_off(slot_count).into_iter();
        for (&id, head) in &self.heads {
            let mut check = Head {
                lane: head.lane,
                ..Head::default()
            };
            let mut updates = Vec::new();
            while check.count < head.count {
                if rows.len() == 0 {
                    batch.clear();
                    batch.extend(keys.by_ref().take(crate::facts::DIGEST_PAGE));
                    rows = cells_many(store, &batch).await?.into_iter();
                    if rows.len() != batch.len() {
                        return Err(format!("incomplete journal batch for cell {id}"));
                    }
                }
                let bytes = rows
                    .next()
                    .flatten()
                    .ok_or_else(|| format!("missing journal update for cell {id}"))?;
                let update: CellJournalUpdate =
                    serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
                if update.session_id != session
                    || update.cell_id != id
                    || update.header.is_some() != updates.is_empty()
                {
                    return Err(format!("misplaced journal update for cell {id}"));
                }
                check.push(&update, &bytes);
                updates.push(update);
            }
            if check != *head {
                return Err(format!("journal digest mismatch for cell {id}"));
            }
            cells.insert(id, updates);
        }
        Ok(values)
    }
}

pub(super) fn decode(json: &[u8]) -> Result<Cells, String> {
    let (heads, refs): (BTreeMap<u64, Head>, SlotsByCell) =
        serde_json::from_slice(json).map_err(|error| error.to_string())?;
    if heads.keys().ne(refs.keys()) {
        return Err("journal slots disagree with the live cells".into());
    }
    let mut lanes = BTreeSet::new();
    for (&id, head) in &heads {
        if head.count == 0 || !lanes.insert(head.lane) {
            return Err(format!("invalid journal lane for cell {id}"));
        }
    }
    Ok(Cells {
        refs,
        pages: Pages {
            heads,
            ..Pages::default()
        },
        ..Cells::default()
    })
}
