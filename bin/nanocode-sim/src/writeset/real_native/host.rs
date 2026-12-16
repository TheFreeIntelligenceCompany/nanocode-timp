use std::{
    future::Future,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlDialect, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
    StoreFuture,
};
use nanocode_store_sqlite::{Sqlite, Synchronous};
use nanocode_sync::Atom;

const WAL_SALT: std::ops::Range<usize> = 16..24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kill {
    Before,
    After,
    Torn,
}

impl Kill {
    pub const ALL: [Self; 3] = [Self::Before, Self::After, Self::Torn];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
            Self::Torn => "torn",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kill| kill.name() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    Sql,
    Model,
    Dispatched,
    Effected,
    Finished,
}

impl Point {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sql => "sql",
            Self::Model => "model",
            Self::Dispatched => "dispatched",
            Self::Effected => "effected",
            Self::Finished => "finished",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    wal: u64,
    salt: [u8; 8],
    main: (u64, Option<std::time::SystemTime>),
}

pub struct Killer {
    at: Option<(u64, Kill)>,
    reached: AtomicU64,
    db: PathBuf,
    durable: Atom<Option<Mark>>,
}

impl Killer {
    pub fn new(db: &Path, at: Option<(u64, Kill)>) -> Arc<Self> {
        Arc::new(Self {
            at,
            reached: AtomicU64::new(0),
            db: db.to_owned(),
            durable: Atom::new(None),
        })
    }

    pub fn reached(&self) -> u64 {
        self.reached.load(Ordering::Acquire)
    }

    fn draw(&self) -> Option<Kill> {
        let number = self.reached.fetch_add(1, Ordering::AcqRel);
        self.at
            .and_then(|(at, kill)| (at == number).then_some(kill))
    }

    pub fn point(&self, point: Point) {
        match self.draw() {
            Some(Kill::Torn) => die(point, Some(self.torn(self.mark()))),
            Some(_) => die(point, None),
            None => {}
        }
    }

    fn mark(&self) -> Mark {
        let (wal, salt) = std::fs::read(wal_path(&self.db)).map_or((0, [0; 8]), |bytes| {
            let mut salt = [0; 8];
            if let Some(read) = bytes.get(WAL_SALT) {
                salt.copy_from_slice(read);
            }
            (bytes.len() as u64, salt)
        });
        let main = std::fs::metadata(&self.db)
            .map_or((0, None), |meta| (meta.len(), meta.modified().ok()));
        Mark { wal, salt, main }
    }

    fn settled(&self, ordered: bool) {
        if !ordered {
            self.durable.set(Some(self.mark()));
        }
    }

    fn torn(&self, before: Mark) -> (u64, u64) {
        let after = self.mark();
        if after.salt != before.salt || after.main != before.main {
            return (0, 0);
        }
        let low = match *self.durable.get() {
            Some(durable) if durable.salt == before.salt && durable.main == before.main => {
                durable.wal
            }
            _ => before.wal,
        };
        if after.wal <= low {
            return (0, 0);
        }
        (low, after.wal)
    }
}

pub fn wal_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

pub fn shm_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push("-shm");
    PathBuf::from(name)
}

fn die(point: Point, torn: Option<(u64, u64)>) -> ! {
    let (low, high) = torn.unwrap_or((0, 0));
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "NATIVE kill {} {low} {high}", point.name());
    let _ = out.flush();
    drop(out);
    loop {
        std::thread::park();
    }
}

pub struct Killing {
    inner: Sqlite,
    killer: Arc<Killer>,
    ordered_acknowledged: bool,
}

impl Killing {
    pub fn open(
        path: &Path,
        synchronous: Synchronous,
        killer: Arc<Killer>,
        ordered_acknowledged: bool,
    ) -> Result<Arc<Self>, StoreError> {
        Ok(Arc::new(Self {
            inner: Sqlite::open(path, synchronous)?,
            killer,
            ordered_acknowledged,
        }))
    }

    fn settle(&self, access: SqlAccess, settle: Settle) -> Settle {
        match access {
            SqlAccess::Write if self.ordered_acknowledged => Settle::Ordered,
            _ => settle,
        }
    }

    async fn around<T>(
        &self,
        access: SqlAccess,
        settle: Settle,
        call: impl Future<Output = Result<T, StoreError>>,
    ) -> Result<T, StoreError> {
        if access == SqlAccess::Read {
            return call.await;
        }
        let ordered = access == SqlAccess::Write && settle == Settle::Ordered;
        let mark = self.killer.mark();
        let kill = self.killer.draw();
        if kill == Some(Kill::Before) {
            die(Point::Sql, None);
        }
        let answered = call.await;
        match kill {
            Some(Kill::After) => die(Point::Sql, None),
            Some(Kill::Torn) => die(Point::Sql, Some(self.killer.torn(mark))),
            _ => self.killer.settled(ordered),
        }
        answered
    }
}

impl Sql for Killing {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.write(Settle::Durable, operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        self.inner.call_bound()
    }

    fn row_bytes_max(&self) -> Option<u64> {
        self.inner.row_bytes_max()
    }

    fn run<'a>(
        &'a self,
        access: SqlAccess,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        if access == SqlAccess::Write {
            return self.write(Settle::Durable, operation, statements);
        }
        Box::pin(self.around(
            access,
            Settle::Durable,
            self.inner.run(access, operation, statements),
        ))
    }

    fn write<'a>(
        &'a self,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        let settle = self.settle(SqlAccess::Write, settle);
        Box::pin(self.around(
            SqlAccess::Write,
            settle,
            self.inner.write(settle, operation, statements),
        ))
    }

    fn dialect(&self) -> SqlDialect {
        self.inner.dialect()
    }

    fn binary_rows(&self) -> bool {
        self.inner.binary_rows()
    }

    fn stream<'a>(
        &'a self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let settle = self.settle(access, settle);
        Box::pin(
            self.around(
                access,
                settle,
                self.inner
                    .stream(access, settle, operation, statements, sink),
            ),
        )
    }
}
