//! The connection to the library's Postgres (nelsong6/home-cluster, k8s/postgres): rows read and written with the
//! few types the store has, transactions, and what a lost connection leaves. As kb-service's.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use postgres::config::SslMode;
use postgres::types::{IsNull, ToSql, Type as Pg, to_sql_checked};
use postgres::{Client, Config, Statement};
use tokio_postgres_rustls::MakeRustlsConnect;

/// What went wrong with the database.
#[derive(Debug)]
pub enum DbError {
    /// The one row asked for isn't there.
    NoRow,
    /// There is no connection, and none could be made.
    Away(String),
    Pg(postgres::Error),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            DbError::NoRow => write!(f, "no such row"),
            DbError::Away(e) => write!(f, "it can't be reached: {e}"),
            DbError::Pg(e) => write!(f, "{}", say(e)),
        }
    }
}

impl From<postgres::Error> for DbError {
    fn from(e: postgres::Error) -> DbError {
        DbError::Pg(e)
    }
}

/// An error in the server's own words, else the client's with what is behind it.
pub fn say(e: &postgres::Error) -> String {
    if let Some(d) = e.as_db_error() {
        return d.message().to_string();
    }
    let mut out = e.to_string();
    let mut at: &dyn std::error::Error = e;
    while let Some(next) = at.source() {
        out += &format!(": {next}");
        at = next;
    }
    out
}

/// A row that may not be there.
pub trait Optional<T> {
    fn optional(self) -> Result<Option<T>, DbError>;
}

impl<T> Optional<T> for Result<T, DbError> {
    fn optional(self) -> Result<Option<T>, DbError> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(DbError::NoRow) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---- Values ----

/// A value given to a statement.
#[derive(Clone, Debug)]
pub enum P {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

impl ToSql for P {
    fn to_sql(
        &self,
        ty: &Pg,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match (self, ty) {
            (P::Null, _) => Ok(IsNull::Yes),
            (P::Int(i), &Pg::INT8) => i.to_sql(ty, out),
            (P::Real(f), &Pg::FLOAT8) => f.to_sql(ty, out),
            (P::Text(t), ty) if <&str as ToSql>::accepts(ty) => t.as_str().to_sql(ty, out),
            _ => Err(format!("{self:?} doesn't go into a column of type {ty}").into()),
        }
    }
    fn accepts(_: &Pg) -> bool {
        true
    }
    to_sql_checked!();
}

pub trait ToP {
    fn to_p(&self) -> P;
}
impl ToP for str {
    fn to_p(&self) -> P {
        P::Text(self.to_string())
    }
}
impl ToP for String {
    fn to_p(&self) -> P {
        P::Text(self.clone())
    }
}
impl ToP for i64 {
    fn to_p(&self) -> P {
        P::Int(*self)
    }
}
impl<T: ToP> ToP for Option<T> {
    fn to_p(&self) -> P {
        self.as_ref().map_or(P::Null, ToP::to_p)
    }
}
impl<T: ToP + ?Sized> ToP for &T {
    fn to_p(&self) -> P {
        (**self).to_p()
    }
}

/// The values of a statement's $1, $2 ...
macro_rules! params {
    ($($v:expr),* $(,)?) => {{
        let given: Vec<$crate::db::P> = vec![$($crate::db::ToP::to_p(&$v)),*];
        given
    }};
}
pub(crate) use params;

/// A row, read by position.
pub struct Row(postgres::Row);

pub trait Read: Sized {
    fn read(r: &postgres::Row, i: usize) -> Result<Self, postgres::Error>;
}
impl Read for String {
    fn read(r: &postgres::Row, i: usize) -> Result<String, postgres::Error> {
        r.try_get(i)
    }
}
impl Read for i64 {
    fn read(r: &postgres::Row, i: usize) -> Result<i64, postgres::Error> {
        r.try_get(i)
    }
}
impl Read for Option<f64> {
    fn read(r: &postgres::Row, i: usize) -> Result<Option<f64>, postgres::Error> {
        r.try_get(i)
    }
}
impl Read for Option<i64> {
    fn read(r: &postgres::Row, i: usize) -> Result<Option<i64>, postgres::Error> {
        r.try_get(i)
    }
}
impl Read for Option<String> {
    fn read(r: &postgres::Row, i: usize) -> Result<Option<String>, postgres::Error> {
        r.try_get(i)
    }
}

impl Row {
    pub fn columns(&self) -> usize {
        self.0.len()
    }
    pub fn get<T: Read>(&self, i: usize) -> Result<T, DbError> {
        Ok(T::read(&self.0, i)?)
    }
}

// ---- The connection ----

/// How long one statement of ours may take. None takes a second; past this something is stuck, and
/// everybody waits behind it.
const STATEMENT: &str = "30s";

pub struct Db {
    config: Config,
    client: RefCell<Option<Client>>,
    made: RefCell<HashMap<String, Statement>>,
    /// A transaction is open.
    inside: Cell<bool>,
    /// How many connections there have been.
    count: Cell<u64>,
}

impl Db {
    /// The database at `url`; nothing is connected yet. PGSSLMODE=require, as the cluster sets it,
    /// means what it does to libpq: encrypted always, whoever signed the server's certificate.
    pub fn new(url: &str) -> Result<Db, String> {
        let mut config: Config = url
            .parse()
            .map_err(|_| "the database's address isn't one (postgresql://...)".to_string())?;
        if std::env::var("PGSSLMODE").is_ok_and(|m| m == "require") {
            config.ssl_mode(SslMode::Require);
        }
        config
            .connect_timeout(Duration::from_secs(5))
            .keepalives_idle(Duration::from_secs(30))
            .tcp_user_timeout(Duration::from_secs(20))
            .application_name("shows");
        Ok(Db {
            config,
            client: RefCell::new(None),
            made: RefCell::new(HashMap::new()),
            inside: Cell::new(false),
            count: Cell::new(0),
        })
    }

    /// A connection of its own, for what mustn't share the store's.
    pub fn connect(&self) -> Result<Client, DbError> {
        self.config
            .connect(tls())
            .map_err(|e| DbError::Away(say(&e)))
    }

    /// Another at the same address, not connected yet.
    pub fn other(&self) -> Db {
        Db {
            config: self.config.clone(),
            client: RefCell::new(None),
            made: RefCell::new(HashMap::new()),
            inside: Cell::new(false),
            count: Cell::new(0),
        }
    }

    /// Which connection this is, the first being 1: another may be to another state of the database.
    pub fn connection(&self) -> u64 {
        self.count.get()
    }

    /// Whether there is no connection, or the one there was has ended.
    pub fn lost(&self) -> bool {
        self.client.borrow().as_ref().is_none_or(Client::is_closed)
    }

    /// The client, connected anew when it is gone. Within a transaction a lost connection is an
    /// error and no new one: what the transaction did is undone.
    fn with<T>(
        &self,
        f: impl FnOnce(&mut Client) -> Result<T, postgres::Error>,
    ) -> Result<T, DbError> {
        if self.lost() {
            if self.inside.get() {
                return Err(DbError::Away(
                    "the connection ended in the middle".to_string(),
                ));
            }
            self.made.borrow_mut().clear();
            let mut c = self.connect()?;
            c.batch_execute(&format!("SET statement_timeout = '{STATEMENT}'"))?;
            *self.client.borrow_mut() = Some(c);
            self.count.set(self.count.get() + 1);
        }
        let mut client = self.client.borrow_mut();
        let c = client
            .as_mut()
            .ok_or_else(|| DbError::Away("no connection".to_string()))?;
        Ok(f(c)?)
    }

    fn statement(&self, sql: &str) -> Result<Statement, DbError> {
        // Before looking: connecting anew forgets the statements of the old connection.
        self.with(|_| Ok(()))?;
        if let Some(s) = self.made.borrow().get(sql) {
            return Ok(s.clone());
        }
        let s = self.with(|c| c.prepare(sql))?;
        self.made.borrow_mut().insert(sql.to_string(), s.clone());
        Ok(s)
    }

    pub fn batch(&self, sql: &str) -> Result<(), DbError> {
        self.with(|c| c.batch_execute(sql))
    }

    pub fn execute(&self, sql: &str, p: impl AsRef<[P]>) -> Result<u64, DbError> {
        let s = self.statement(sql)?;
        self.with(|c| c.execute(&s, &refs(p.as_ref())))
    }

    /// A query, to be run with query_map.
    pub fn prepare(&self, sql: &str) -> Result<Query<'_>, DbError> {
        Ok(Query {
            db: self,
            sql: sql.to_string(),
        })
    }

    /// The first row; NoRow without one.
    pub fn query_row<T>(
        &self,
        sql: &str,
        p: impl AsRef<[P]>,
        f: impl FnOnce(&Row) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let s = self.statement(sql)?;
        let rows = self.with(|c| c.query(&s, &refs(p.as_ref())))?;
        match rows.into_iter().next() {
            Some(r) => f(&Row(r)),
            None => Err(DbError::NoRow),
        }
    }

    /// A transaction that changes the library. One at a time, whichever copy of the service it is
    /// in, so the numbers are in the order in which the changes commit.
    pub fn change(&self) -> Result<Tx<'_>, DbError> {
        let tx = self.begin("BEGIN")?;
        tx.batch("SELECT pg_advisory_xact_lock(1)")?;
        Ok(tx)
    }

    /// The same, for as long as `stop` isn't called.
    pub fn start(&self) -> Result<(), DbError> {
        self.stop(false)?;
        std::mem::forget(self.change()?);
        Ok(())
    }

    /// Ends what `start` began: kept, or undone.
    pub fn stop(&self, keep: bool) -> Result<(), DbError> {
        if !self.inside.get() {
            return Ok(());
        }
        let tx = Tx {
            db: self,
            over: Cell::new(false),
        };
        if keep { tx.commit() } else { Ok(()) }
    }

    pub fn is_inside(&self) -> bool {
        self.inside.get()
    }

    fn begin(&self, sql: &str) -> Result<Tx<'_>, DbError> {
        if let Err(e) = self.batch(sql) {
            // A connection that had ended without a sign of it: nothing was done yet.
            if !self.lost() {
                return Err(e);
            }
            self.batch(sql)?;
        }
        self.inside.set(true);
        Ok(Tx {
            db: self,
            over: Cell::new(false),
        })
    }
}

fn refs(p: &[P]) -> Vec<&(dyn ToSql + Sync)> {
    p.iter().map(|v| v as &(dyn ToSql + Sync)).collect()
}

pub struct Query<'a> {
    db: &'a Db,
    sql: String,
}

impl Query<'_> {
    /// Every row, each made into something by `f`.
    pub fn query_map<T>(
        &mut self,
        p: impl AsRef<[P]>,
        mut f: impl FnMut(&Row) -> Result<T, DbError>,
    ) -> Result<std::vec::IntoIter<Result<T, DbError>>, DbError> {
        let s = self.db.statement(&self.sql)?;
        let rows = self.db.with(|c| c.query(&s, &refs(p.as_ref())))?;
        let made: Vec<_> = rows.into_iter().map(|r| f(&Row(r))).collect();
        Ok(made.into_iter())
    }
}

/// A transaction; undone when it is dropped before commit.
pub struct Tx<'a> {
    db: &'a Db,
    over: Cell<bool>,
}

impl std::ops::Deref for Tx<'_> {
    type Target = Db;
    fn deref(&self) -> &Db {
        self.db
    }
}

impl Tx<'_> {
    pub fn commit(self) -> Result<(), DbError> {
        self.over.set(true);
        self.db.inside.set(false);
        // Not through `with`: a connection made anew would commit nothing and say it went well.
        match self.db.client.borrow_mut().as_mut() {
            Some(c) if !c.is_closed() => {
                c.batch_execute("COMMIT")?;
                Ok(())
            }
            _ => Err(DbError::Away(
                "the connection ended before the change was kept".to_string(),
            )),
        }
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if !self.over.get() {
            self.db.inside.set(false);
            let mut client = self.db.client.borrow_mut();
            // One that can't be undone is on a connection that is of no more use.
            if client
                .as_mut()
                .is_some_and(|c| c.batch_execute("ROLLBACK").is_err())
            {
                *client = None;
            }
        }
    }
}

// ---- TLS ----

#[allow(deprecated)] // netclient has the same provider: one TLS in the program
fn tls() -> MakeRustlsConnect {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("ring has the default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnySigner(provider)))
        .with_no_client_auth();
    MakeRustlsConnect::new(config)
}

/// Takes any certificate, as libpq's sslmode=require does: the server's is signed by a key of the
/// cluster's own that its services aren't given. The server still proves it holds its key, and the
/// password goes as SCRAM, never itself.
#[derive(Debug)]
struct AnySigner(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AnySigner {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
