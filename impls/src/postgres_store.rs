use crate::migrations::*;

use api::error::VssError;
use api::kv_store::{GLOBAL_VERSION_KEY, INITIAL_RECORD_VERSION, KvStore};
use api::types::{
	DeleteObjectRequest, DeleteObjectResponse, GetObjectRequest, GetObjectResponse, KeyValue,
	ListKeyVersionsRequest, ListKeyVersionsResponse, PutObjectRequest, PutObjectResponse,
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use std::cmp::min;
use std::io::{self, Error, ErrorKind};
use std::time::Duration;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::config::TargetSessionAttrs;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Config, NoTls, SimpleQueryMessage, Socket, Transaction, error};

use log::{debug, info, warn};

#[cfg(feature = "postgres-native-tls")]
pub use native_tls::Certificate;

pub(crate) struct VssDbRecord {
	pub(crate) user_token: String,
	pub(crate) store_id: String,
	pub(crate) key: String,
	pub(crate) value: Vec<u8>,
	pub(crate) version: i64,
	pub(crate) created_at: chrono::DateTime<Utc>,
	pub(crate) last_updated_at: chrono::DateTime<Utc>,
}
const KEY_COLUMN: &str = "key";
const VALUE_COLUMN: &str = "value";
const VERSION_COLUMN: &str = "version";
const SORT_ORDER_COLUMN: &str = "sort_order";

/// Page token is the `sort_order` value of the last item in the previous page,
/// encoded as a decimal string.
fn encode_page_token(sort_order: i64) -> String {
	sort_order.to_string()
}

fn decode_page_token(token: &str) -> Result<i64, VssError> {
	let invalid = || VssError::InvalidRequestError("Invalid page token".to_string());
	let sort_order = token.parse::<i64>().map_err(|_| invalid())?;
	if sort_order < 0 {
		return Err(invalid());
	}
	Ok(sort_order)
}

/// The maximum number of key versions that can be returned in a single page.
///
/// This constant helps control memory and bandwidth usage for list operations,
/// preventing overly large payloads. If the number of results exceeds this limit,
/// the response will be paginated.
pub const LIST_KEY_VERSIONS_MAX_PAGE_SIZE: i32 = 100;

/// The maximum number of items allowed in a single `PutObjectRequest`.
///
/// Setting an upper bound on the number of items helps ensure that
/// each request stays within acceptable memory and performance limits.
/// Exceeding this value will result in request rejection through [`VssError::InvalidRequestError`].
pub const MAX_PUT_REQUEST_ITEM_COUNT: usize = 1000;

const POOL_SIZE: usize = 10;

/// The maximum time to establish a connection to the database, including TLS and authentication.
const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The maximum time for the TCP handshake with one address. It is shorter than
/// [`DB_CONNECT_TIMEOUT`] to leave time for the next address, if the endpoint has several.
const DB_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// The maximum time to wait for a pooled connection to confirm that it is usable.
const DB_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

struct DbConnection {
	client: Client,
	/// The task that drives the connection. It owns the socket.
	driver: JoinHandle<()>,
}

struct SmallPool<T> {
	connections: [Mutex<DbConnection>; POOL_SIZE],
	endpoint: String,
	db_name: String,
	tls: T,
}

impl<T> SmallPool<T>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	async fn new(postgres_endpoint: &str, vss_db: &str, tls: T) -> Result<Self, Error> {
		let connections = [
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
			Mutex::new(make_db_connection(postgres_endpoint, vss_db, tls.clone()).await?),
		];

		let pool = SmallPool {
			connections,
			endpoint: String::from(postgres_endpoint),
			db_name: String::from(vss_db),
			tls,
		};
		Ok(pool)
	}

	async fn get(&self) -> Result<MappedMutexGuard<'_, Client>, Error> {
		let mut conn = tokio::select! {
			conn_0 = self.connections[0].lock() => conn_0,
			conn_1 = self.connections[1].lock() => conn_1,
			conn_2 = self.connections[2].lock() => conn_2,
			conn_3 = self.connections[3].lock() => conn_3,
			conn_4 = self.connections[4].lock() => conn_4,
			conn_5 = self.connections[5].lock() => conn_5,
			conn_6 = self.connections[6].lock() => conn_6,
			conn_7 = self.connections[7].lock() => conn_7,
			conn_8 = self.connections[8].lock() => conn_8,
			conn_9 = self.connections[9].lock() => conn_9,
		};
		self.ensure_connected(&mut conn).await?;
		Ok(MutexGuard::map(conn, |conn| &mut conn.client))
	}

	async fn ensure_connected(&self, conn: &mut DbConnection) -> Result<(), Error> {
		if conn.client.is_closed() || !is_writable(&conn.client).await {
			debug!("Rotating connection to the postgres database");
			// Dropping the client isn't enough: the driver first waits for the pending responses,
			// which may never come. This also closes the client, so if reconnecting fails, the next
			// caller reconnects right away instead of waiting for this connection again.
			conn.driver.abort();
			*conn = make_db_connection(&self.endpoint, &self.db_name, self.tls.clone()).await?;
		}
		Ok(())
	}
}

/// A [PostgreSQL](https://www.postgresql.org/) based backend implementation for VSS.
pub struct PostgresBackend<T>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	<T as MakeTlsConnect<Socket>>::Stream: Send + Sync,
	<T as MakeTlsConnect<Socket>>::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	pool: SmallPool<T>,
}

/// A postgres backend with plaintext connections to the database
pub type PostgresPlaintextBackend = PostgresBackend<NoTls>;

/// A postgres backend with TLS connections to the database
#[cfg(feature = "postgres-native-tls")]
pub type PostgresTlsBackend = PostgresBackend<postgres_native_tls::MakeTlsConnector>;

/// Returns whether the connection is alive and the server at the other end accepts writes.
///
/// After a failover, the previous writer can come back as a read-only replica. A connection to it is
/// healthy, but every write fails, so it has to be replaced just like a broken one.
async fn is_writable(client: &Client) -> bool {
	match timeout(DB_CHECK_TIMEOUT, client.simple_query("SHOW transaction_read_only")).await {
		Ok(Ok(messages)) => messages.iter().any(|message| match message {
			SimpleQueryMessage::Row(row) => row.try_get(0).ok().flatten() == Some("off"),
			_ => false,
		}),
		Ok(Err(_)) | Err(_) => false,
	}
}

async fn make_db_connection<T>(
	postgres_endpoint: &str, db_name: &str, tls: T,
) -> Result<DbConnection, Error>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	let dsn = format!("{}/{}", postgres_endpoint, db_name);
	let mut config: Config = dsn
		.parse()
		.map_err(|e| Error::new(ErrorKind::Other, format!("Invalid connection settings: {}", e)))?;
	// Refuse a read-only replica, which the endpoint can still resolve to right after a failover.
	config.target_session_attrs(TargetSessionAttrs::ReadWrite);
	// This only covers the TCP handshake, so also put a limit on the whole attempt.
	config.connect_timeout(DB_TCP_CONNECT_TIMEOUT);
	let (client, connection) = timeout(DB_CONNECT_TIMEOUT, config.connect(tls))
		.await
		.map_err(|_| Error::new(ErrorKind::TimedOut, "Connection error: timed out"))?
		.map_err(|e| Error::new(ErrorKind::Other, format!("Connection error: {}", e)))?;
	// Connection must be driven on a separate task, and will resolve when the client is dropped and
	// all its pending responses have arrived
	let driver = tokio::spawn(async move {
		if let Err(e) = connection.await {
			warn!("Connection error: {}", e);
		}
	});
	Ok(DbConnection { client, driver })
}

async fn create_database<T>(
	postgres_endpoint: &str, default_db: &str, db_name: &str, tls: T,
) -> Result<(), Error>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	let client = make_db_connection(postgres_endpoint, default_db, tls).await?.client;

	let num_rows = client.execute(CHECK_DB_STMT, &[&db_name]).await.map_err(|e| {
		Error::new(
			ErrorKind::Other,
			format!("Failed to check presence of database {}: {}", db_name, e),
		)
	})?;
	if num_rows == 0 {
		let stmt = format!("{} {};", INIT_DB_CMD, db_name);
		client.execute(&stmt, &[]).await.map_err(|e| {
			Error::new(ErrorKind::Other, format!("Failed to create database {}: {}", db_name, e))
		})?;
		info!("Created database {}", db_name);
	}

	Ok(())
}

#[cfg(test)]
async fn drop_database<T>(
	postgres_endpoint: &str, default_db: &str, db_name: &str, tls: T,
) -> Result<(), Error>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	let client = make_db_connection(postgres_endpoint, default_db, tls).await?.client;

	let drop_database_statement = format!("{} {};", DROP_DB_CMD, db_name);
	let num_rows = client.execute(&drop_database_statement, &[]).await.map_err(|e| {
		Error::new(ErrorKind::Other, format!("Failed to drop database {}: {}", db_name, e))
	})?;
	assert_eq!(num_rows, 0);

	Ok(())
}

impl PostgresPlaintextBackend {
	/// Constructs a [`PostgresPlaintextBackend`] using `postgres_endpoint` for PostgreSQL connection information.
	pub async fn new(
		postgres_endpoint: &str, default_db: &str, vss_db: &str,
	) -> Result<Self, Error> {
		PostgresBackend::new_internal(postgres_endpoint, default_db, vss_db, NoTls).await
	}
}

#[cfg(feature = "postgres-native-tls")]
impl PostgresTlsBackend {
	/// Constructs a [`PostgresTlsBackend`] using `postgres_endpoint` for PostgreSQL connection information.
	pub async fn new(
		postgres_endpoint: &str, default_db: &str, vss_db: &str, crt_pem: Option<&str>,
	) -> Result<Self, Error> {
		let mut builder = native_tls::TlsConnector::builder();
		if let Some(pem) = crt_pem {
			let crt = Certificate::from_pem(pem.as_bytes()).map_err(|e| {
				Error::new(
					ErrorKind::Other,
					format!("Failed to parse the PEM formatted certificate: {}", e),
				)
			})?;
			builder.add_root_certificate(crt);
		}
		let connector = builder.build().map_err(|e| {
			Error::new(ErrorKind::Other, format!("Error building tls connector: {}", e))
		})?;
		PostgresBackend::new_internal(
			postgres_endpoint,
			default_db,
			vss_db,
			postgres_native_tls::MakeTlsConnector::new(connector),
		)
		.await
	}
}

impl<T> PostgresBackend<T>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<<T as MakeTlsConnect<Socket>>::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	async fn new_internal(
		postgres_endpoint: &str, default_db: &str, vss_db: &str, tls: T,
	) -> Result<Self, Error> {
		create_database(postgres_endpoint, default_db, vss_db, tls.clone()).await?;

		let pool = SmallPool::new(postgres_endpoint, vss_db, tls).await?;
		let postgres_backend = PostgresBackend { pool };

		#[cfg(not(test))]
		postgres_backend.migrate_vss_database(MIGRATIONS).await?;

		Ok(postgres_backend)
	}

	async fn migrate_vss_database(&self, migrations: &[&str]) -> Result<(usize, usize), Error> {
		let mut conn = self.pool.get().await?;
		// Get the next migration to be applied.
		let migration_start = match conn.query_one(GET_VERSION_STMT, &[]).await {
			Ok(row) => {
				let i: i32 = row.get(DB_VERSION_COLUMN);
				usize::try_from(i).expect("The column should always contain unsigned integers")
			},
			Err(e) => {
				// If the table is not defined, start at migration 0
				if let Some(&error::SqlState::UNDEFINED_TABLE) = e.code() {
					0
				} else {
					return Err(Error::new(
						ErrorKind::Other,
						format!("Failed to query the version of the database schema: {}", e),
					));
				}
			},
		};

		let tx = conn
			.transaction()
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Transaction start error: {}", e)))?;

		if migration_start == migrations.len() {
			// No migrations needed, we are done
			return Ok((migration_start, migrations.len()));
		} else if migration_start > migrations.len() {
			panic!("We do not allow downgrades");
		}

		info!("Applying migration(s) {} through {}", migration_start, migrations.len() - 1);

		for (idx, &stmt) in (&migrations[migration_start..]).iter().enumerate() {
			let _num_rows = tx.execute(stmt, &[]).await.map_err(|e| {
				Error::new(
					ErrorKind::Other,
					format!(
						"Database migration no {} with stmt {} failed: {}",
						migration_start + idx,
						stmt,
						e
					),
				)
			})?;
		}

		let num_rows = tx
			.execute(
				LOG_MIGRATION_STMT,
				&[&i32::try_from(migration_start).expect("Read from an i32 further above")],
			)
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Failed to log database migration: {}", e))
			})?;
		assert_eq!(num_rows, 1, "LOG_MIGRATION_STMT should only add one row at a time");

		let next_migration_start =
			i32::try_from(migrations.len()).expect("Length is definitely smaller than i32::MAX");
		let num_rows =
			tx.execute(UPDATE_VERSION_STMT, &[&next_migration_start]).await.map_err(|e| {
				Error::new(
					ErrorKind::Other,
					format!("Failed to update the version of the schema: {}", e),
				)
			})?;
		assert_eq!(
			num_rows, 1,
			"UPDATE_VERSION_STMT should only update the unique row in the version table"
		);

		tx.commit().await.map_err(|e| {
			Error::new(ErrorKind::Other, format!("Transaction commit error: {}", e))
		})?;

		Ok((migration_start, migrations.len()))
	}

	#[cfg(test)]
	async fn get_schema_version(&self) -> usize {
		let conn = self.pool.get().await.unwrap();
		let row = conn.query_one(GET_VERSION_STMT, &[]).await.unwrap();
		usize::try_from(row.get::<&str, i32>(DB_VERSION_COLUMN)).unwrap()
	}

	#[cfg(test)]
	async fn get_upgrades_list(&self) -> Vec<usize> {
		let conn = self.pool.get().await.unwrap();
		let rows = conn.query(GET_MIGRATION_LOG_STMT, &[]).await.unwrap();
		rows.iter()
			.map(|row| usize::try_from(row.get::<&str, i32>(MIGRATION_LOG_COLUMN)).unwrap())
			.collect()
	}

	fn build_vss_record(&self, user_token: String, store_id: String, kv: KeyValue) -> VssDbRecord {
		let now = Utc::now();
		VssDbRecord {
			user_token,
			store_id,
			key: kv.key,
			value: kv.value.to_vec(),
			version: kv.version,
			created_at: now,
			last_updated_at: now,
		}
	}

	async fn execute_non_conditional_upsert(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		let stmt = format!("INSERT INTO vss_db (user_token, store_id, key, value, version, created_at, last_updated_at)
                    VALUES ($1, $2, $3, $4, {}, $5, $6)
                    ON CONFLICT (user_token, store_id, key) DO UPDATE
                    SET value = EXCLUDED.value, version = {}, last_updated_at = EXCLUDED.last_updated_at", INITIAL_RECORD_VERSION, INITIAL_RECORD_VERSION);
		let num_rows = transaction
			.execute(
				&stmt,
				&[
					&vss_record.user_token,
					&vss_record.store_id,
					&vss_record.key,
					&vss_record.value,
					&vss_record.created_at,
					&vss_record.last_updated_at,
				],
			)
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Database operation failed. {}", e))
			})?;
		Ok(num_rows)
	}

	async fn execute_conditional_insert(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		let stmt = format!("INSERT INTO vss_db (user_token, store_id, key, value, version, created_at, last_updated_at)
                    VALUES ($1, $2, $3, $4, {}, $5, $6)
                    ON CONFLICT DO NOTHING", INITIAL_RECORD_VERSION);
		let num_rows = transaction
			.execute(
				&stmt,
				&[
					&vss_record.user_token,
					&vss_record.store_id,
					&vss_record.key,
					&vss_record.value,
					&vss_record.created_at,
					&vss_record.last_updated_at,
				],
			)
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Database operation failed. {}", e))
			})?;
		Ok(num_rows)
	}

	async fn execute_conditional_update(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		let stmt = "UPDATE vss_db SET value = $1, version = $2, last_updated_at = $3
                    WHERE user_token = $4 AND store_id = $5 AND key = $6 AND version = $7";
		let num_rows = transaction
			.execute(
				stmt,
				&[
					&vss_record.value,
					&vss_record.version.saturating_add(1),
					&vss_record.last_updated_at,
					&vss_record.user_token,
					&vss_record.store_id,
					&vss_record.key,
					&vss_record.version,
				],
			)
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Database operation failed. {}", e))
			})?;
		Ok(num_rows)
	}

	async fn execute_put_object_query(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		if vss_record.version == -1 {
			self.execute_non_conditional_upsert(transaction, vss_record).await
		} else if vss_record.version == 0 {
			self.execute_conditional_insert(transaction, vss_record).await
		} else {
			self.execute_conditional_update(transaction, vss_record).await
		}
	}

	async fn execute_non_conditional_delete(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		let stmt = "DELETE FROM vss_db WHERE user_token = $1 AND store_id = $2 AND key = $3";
		let num_rows = transaction
			.execute(stmt, &[&vss_record.user_token, &vss_record.store_id, &vss_record.key])
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Database operation failed. {}", e))
			})?;
		Ok(num_rows)
	}

	async fn execute_conditional_delete(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		let stmt = "DELETE FROM vss_db WHERE user_token = $1 AND store_id = $2 AND key = $3 AND version = $4";
		let num_rows = transaction
			.execute(
				stmt,
				&[
					&vss_record.user_token,
					&vss_record.store_id,
					&vss_record.key,
					&vss_record.version,
				],
			)
			.await
			.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Database operation failed. {}", e))
			})?;
		Ok(num_rows)
	}

	async fn execute_delete_object_query(
		&self, transaction: &Transaction<'_>, vss_record: &VssDbRecord,
	) -> io::Result<u64> {
		if vss_record.version == -1 {
			self.execute_non_conditional_delete(transaction, vss_record).await
		} else {
			self.execute_conditional_delete(transaction, vss_record).await
		}
	}
}

#[async_trait]
impl<T> KvStore for PostgresBackend<T>
where
	T: MakeTlsConnect<Socket> + Clone + Send + Sync + 'static,
	T::Stream: Send + Sync,
	T::TlsConnect: Send,
	<T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
	async fn get(
		&self, user_token: String, request: GetObjectRequest,
	) -> Result<GetObjectResponse, VssError> {
		let conn = self.pool.get().await?;
		let stmt = "SELECT key, value, version FROM vss_db WHERE user_token = $1 AND store_id = $2 AND key = $3";
		let row = conn
			.query_opt(stmt, &[&user_token, &request.store_id, &request.key])
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Query error: {}", e)))?;

		let key_value = if let Some(row) = row {
			KeyValue {
				key: row.get(KEY_COLUMN),
				value: Bytes::from(row.get::<_, Vec<u8>>(VALUE_COLUMN)),
				version: row.get(VERSION_COLUMN),
			}
		} else if request.key == GLOBAL_VERSION_KEY {
			KeyValue { key: GLOBAL_VERSION_KEY.to_string(), value: Bytes::new(), version: 0 }
		} else {
			return Err(VssError::NoSuchKeyError("Requested key not found.".to_string()));
		};
		Ok(GetObjectResponse { value: Some(key_value) })
	}

	async fn put(
		&self, user_token: String, request: PutObjectRequest,
	) -> Result<PutObjectResponse, VssError> {
		let store_id = request.store_id;
		if request.transaction_items.len() + request.delete_items.len() > MAX_PUT_REQUEST_ITEM_COUNT
		{
			return Err(VssError::InvalidRequestError(format!(
				"Number of write items per request should be less than equal to {}",
				MAX_PUT_REQUEST_ITEM_COUNT
			)));
		}
		let mut vss_put_records: Vec<VssDbRecord> = request
			.transaction_items
			.into_iter()
			.map(|kv| self.build_vss_record(user_token.to_string(), store_id.to_string(), kv))
			.collect();

		let vss_delete_records: Vec<VssDbRecord> = request
			.delete_items
			.into_iter()
			.map(|kv| self.build_vss_record(user_token.to_string(), store_id.to_string(), kv))
			.collect();

		if let Some(global_version) = request.global_version {
			let global_version_record = self.build_vss_record(
				user_token,
				store_id,
				KeyValue {
					key: GLOBAL_VERSION_KEY.to_string(),
					value: Bytes::new(),
					version: global_version,
				},
			);
			vss_put_records.push(global_version_record);
		}

		let mut conn = self.pool.get().await?;
		let transaction = conn
			.transaction()
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Transaction start error: {}", e)))?;

		let mut batch_results = Vec::new();

		for vss_record in &vss_put_records {
			let num_rows = self.execute_put_object_query(&transaction, vss_record).await?;
			batch_results.push(num_rows);
		}

		for vss_record in &vss_delete_records {
			let num_rows = self.execute_delete_object_query(&transaction, vss_record).await?;
			batch_results.push(num_rows);
		}

		for num_rows in batch_results {
			if num_rows == 0 {
				transaction.rollback().await.map_err(|e| {
					Error::new(ErrorKind::Other, format!("Transaction rollback error: {}", e))
				})?;
				return Err(VssError::ConflictError(
					"Transaction could not be completed due to a possible conflict".to_string(),
				));
			}
		}

		transaction.commit().await.map_err(|e| {
			Error::new(ErrorKind::Other, format!("Transaction commit error: {}", e))
		})?;
		Ok(PutObjectResponse {})
	}

	async fn delete(
		&self, user_token: String, request: DeleteObjectRequest,
	) -> Result<DeleteObjectResponse, VssError> {
		let store_id = request.store_id;
		let key_value = request.key_value.ok_or_else(|| {
			VssError::InvalidRequestError("key_value missing in DeleteObjectRequest".to_string())
		})?;
		let vss_record = self.build_vss_record(user_token, store_id, key_value);

		let mut conn = self.pool.get().await?;
		let transaction = conn
			.transaction()
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Transaction start error: {}", e)))?;

		let num_rows = self.execute_delete_object_query(&transaction, &vss_record).await?;

		if num_rows == 0 {
			transaction.rollback().await.map_err(|e| {
				Error::new(ErrorKind::Other, format!("Transaction rollback error: {}", e))
			})?;
			return Ok(DeleteObjectResponse {});
		}

		transaction.commit().await.map_err(|e| {
			Error::new(ErrorKind::Other, format!("Transaction commit error: {}", e))
		})?;
		Ok(DeleteObjectResponse {})
	}

	async fn list_key_versions(
		&self, user_token: String, request: ListKeyVersionsRequest,
	) -> Result<ListKeyVersionsResponse, VssError> {
		let store_id = &request.store_id;
		let key_prefix = request.key_prefix.as_deref().unwrap_or_default();
		let page_token = &request.page_token;
		let page_size = request.page_size.unwrap_or(i32::MAX);

		// Only fetch global_version for first page.
		// Fetch global_version before fetching any key_versions to ensure that,
		// all current key_versions were stored at global_version or later.
		let mut global_version = None;
		if page_token.is_none() {
			let get_global_version_request = GetObjectRequest {
				store_id: store_id.to_string(),
				key: GLOBAL_VERSION_KEY.to_string(),
			};
			let get_response = self.get(user_token.clone(), get_global_version_request).await?;
			// unwrap safety: get request always return a value when global_version is queried.
			global_version = Some(get_response.value.unwrap().version);
		}

		// When page_size is 0, we can decide how many items to return.
		// Honor the 0 and just give the `global_version`.
		if page_size == 0 {
			return Ok(ListKeyVersionsResponse {
				key_versions: vec![],
				next_page_token: Some(String::new()),
				global_version,
			});
		}

		let limit = min(page_size, LIST_KEY_VERSIONS_MAX_PAGE_SIZE) as i64;
		// Fetch one extra to determine if there are more pages.
		let fetch_limit = limit + 1;

		let conn = self.pool.get().await?;

		let rows = if let Some(token) = page_token {
			let page_sort_order = decode_page_token(token)?;
			let stmt = "SELECT key, version, sort_order FROM vss_db WHERE user_token = $1 AND store_id = $2 AND sort_order < $3 AND starts_with(key, $4) AND key != $5 ORDER BY sort_order DESC LIMIT $6";
			conn.query(
				stmt,
				&[
					&user_token,
					&store_id,
					&page_sort_order,
					&key_prefix,
					&GLOBAL_VERSION_KEY,
					&fetch_limit,
				],
			)
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Query error: {}", e)))?
		} else {
			let stmt = "SELECT key, version, sort_order FROM vss_db WHERE user_token = $1 AND store_id = $2 AND starts_with(key, $3) AND key != $4 ORDER BY sort_order DESC LIMIT $5";
			conn.query(
				stmt,
				&[&user_token, &store_id, &key_prefix, &GLOBAL_VERSION_KEY, &fetch_limit],
			)
			.await
			.map_err(|e| Error::new(ErrorKind::Other, format!("Query error: {}", e)))?
		};

		let limit_usize = limit as usize;
		let has_more = rows.len() > limit_usize;

		let next_page_token = if has_more {
			let last = &rows[limit_usize - 1];
			let last_sort_order: i64 = last.get(SORT_ORDER_COLUMN);
			Some(encode_page_token(last_sort_order))
		} else {
			Some(String::new())
		};

		let key_versions: Vec<_> = rows
			.iter()
			.take(limit_usize)
			.map(|row| KeyValue {
				key: row.get(KEY_COLUMN),
				value: Bytes::new(),
				version: row.get(VERSION_COLUMN),
			})
			.collect();

		Ok(ListKeyVersionsResponse { key_versions, next_page_token, global_version })
	}
}

#[cfg(test)]
mod tests {
	use super::{
		DUMMY_MIGRATION, MIGRATIONS, decode_page_token, drop_database, encode_page_token,
		make_db_connection,
	};
	use crate::postgres_store::PostgresPlaintextBackend;
	use api::define_kv_store_tests;
	use api::kv_store::KvStore;
	use api::types::{
		DeleteObjectRequest, GetObjectRequest, KeyValue, ListKeyVersionsRequest, PutObjectRequest,
	};

	use bytes::Bytes;
	use std::time::Duration;
	use tokio::sync::OnceCell;
	use tokio::time::timeout;
	use tokio_postgres::NoTls;

	const POSTGRES_ENDPOINT: &str = "postgresql://postgres:postgres@localhost:5432";
	const DEFAULT_DB: &str = "postgres";
	const MIGRATIONS_START: usize = 0;
	const MIGRATIONS_END: usize = MIGRATIONS.len();

	static START: OnceCell<()> = OnceCell::const_new();

	async fn put_test_key(
		store: &PostgresPlaintextBackend, user_token: &str, store_id: &str, key: &str,
		global_version: Option<i64>,
	) {
		store
			.put(
				user_token.to_string(),
				PutObjectRequest {
					store_id: store_id.to_string(),
					global_version,
					transaction_items: vec![KeyValue {
						key: key.to_string(),
						value: Bytes::from_static(b"v1"),
						version: 0,
					}],
					delete_items: vec![],
				},
			)
			.await
			.unwrap();
	}

	define_kv_store_tests!(PostgresKvStoreTest, PostgresPlaintextBackend, {
		let vss_db = "postgres_kv_store_tests";
		START
			.get_or_init(|| async {
				let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;
				let store = PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db)
					.await
					.unwrap();
				let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
				assert_eq!(start, MIGRATIONS_START);
				assert_eq!(end, MIGRATIONS_END);
			})
			.await;
		let store =
			PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
		let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
		assert_eq!(start, MIGRATIONS_END);
		assert_eq!(end, MIGRATIONS_END);
		assert_eq!(store.get_upgrades_list().await, [MIGRATIONS_START]);
		assert_eq!(store.get_schema_version().await, MIGRATIONS_END);
		store
	});

	#[tokio::test]
	#[should_panic(expected = "We do not allow downgrades")]
	async fn panic_on_downgrade() {
		let vss_db = "panic_on_downgrade_test";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;
		{
			let mut migrations = MIGRATIONS.to_vec();
			migrations.push(DUMMY_MIGRATION);
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(&migrations).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END + 1);
		};
		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let _ = store.migrate_vss_database(MIGRATIONS).await.unwrap();
		};
	}

	#[tokio::test]
	async fn replaces_read_only_connections() {
		let vss_db = "replaces_read_only_connections";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			store.migrate_vss_database(MIGRATIONS).await.unwrap();

			// Put every pooled connection in the state of a connection to a demoted writer: alive,
			// but refusing writes.
			for conn in &store.pool.connections {
				let conn = conn.lock().await;
				conn.client.batch_execute("SET default_transaction_read_only = on").await.unwrap();
			}

			put_test_key(&store, "token", "store", "k1", None).await;
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn closes_unresponsive_connections() {
		let vss_db = "closes_unresponsive_connections";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let mut store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			// Nothing listens here, so that replacing the connection fails.
			store.pool.endpoint = "postgresql://postgres:postgres@localhost:1".to_string();
			let mut conn = store.pool.connections[0].lock().await;

			// Keep the connection busy, so that it doesn't answer the check in time.
			let query = conn.client.batch_execute("SELECT pg_sleep(60)");
			assert!(timeout(Duration::from_millis(100), query).await.is_err());

			assert!(store.pool.ensure_connected(&mut conn).await.is_err());
			timeout(Duration::from_secs(1), async {
				while !conn.driver.is_finished() || !conn.client.is_closed() {
					tokio::task::yield_now().await;
				}
			})
			.await
			.expect("The unresponsive connection should be closed");
		}

		// The server only notices that the connection is gone after the query, so stop it.
		let conn = make_db_connection(POSTGRES_ENDPOINT, DEFAULT_DB, NoTls).await.unwrap();
		let stmt = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1";
		conn.client.execute(stmt, &[&vss_db]).await.unwrap();
		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn new_migrations_increments_upgrades() {
		let vss_db = "new_migrations_increments_upgrades_test";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;
		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);
			assert_eq!(store.get_upgrades_list().await, [MIGRATIONS_START]);
			assert_eq!(store.get_schema_version().await, MIGRATIONS_END);
		};
		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_END);
			assert_eq!(end, MIGRATIONS_END);
			assert_eq!(store.get_upgrades_list().await, [MIGRATIONS_START]);
			assert_eq!(store.get_schema_version().await, MIGRATIONS_END);
		};

		let mut migrations = MIGRATIONS.to_vec();
		migrations.push(DUMMY_MIGRATION);
		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(&migrations).await.unwrap();
			assert_eq!(start, MIGRATIONS_END);
			assert_eq!(end, MIGRATIONS_END + 1);
			assert_eq!(store.get_upgrades_list().await, [MIGRATIONS_START, MIGRATIONS_END]);
			assert_eq!(store.get_schema_version().await, MIGRATIONS_END + 1);
		};

		migrations.push(DUMMY_MIGRATION);
		migrations.push(DUMMY_MIGRATION);
		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(&migrations).await.unwrap();
			assert_eq!(start, MIGRATIONS_END + 1);
			assert_eq!(end, MIGRATIONS_END + 3);
			assert_eq!(
				store.get_upgrades_list().await,
				[MIGRATIONS_START, MIGRATIONS_END, MIGRATIONS_END + 1]
			);
			assert_eq!(store.get_schema_version().await, MIGRATIONS_END + 3);
		};

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let list = store.get_upgrades_list().await;
			assert_eq!(list, [MIGRATIONS_START, MIGRATIONS_END, MIGRATIONS_END + 1]);
			let version = store.get_schema_version().await;
			assert_eq!(version, MIGRATIONS_END + 3);
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn supports_objects_up_to_non_large_object_threshold() {
		let vss_db = "supports_objects_up_to_non_large_object_threshold";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		const MAXIMUM_SUPPORTED_VALUE_SIZE: usize = 1024 * 1024 * 1024;
		const PROTOCOL_OVERHEAD_MARGIN: usize = 150;

		// Construct entry that's for a field that's the maximum size of a non-"large_object" object
		let large_value = vec![0u8; MAXIMUM_SUPPORTED_VALUE_SIZE - PROTOCOL_OVERHEAD_MARGIN];
		let kv = KeyValue { key: "k1".into(), version: 0, value: Bytes::from(large_value.clone()) };

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);
			assert_eq!(store.get_upgrades_list().await, [MIGRATIONS_START]);
			assert_eq!(store.get_schema_version().await, MIGRATIONS_END);

			// Round trip with non-large_object of threshold size

			store
				.put(
					"token".to_string(),
					PutObjectRequest {
						store_id: "store_id".to_string(),
						global_version: None,
						transaction_items: vec![kv],
						delete_items: vec![],
					},
				)
				.await
				.unwrap();

			let resp_kv = store
				.get(
					"token".to_string(),
					GetObjectRequest { store_id: "store_id".to_string(), key: "k1".to_string() },
				)
				.await
				.unwrap()
				.value
				.unwrap();
			assert_eq!(
				resp_kv.value.len(),
				MAXIMUM_SUPPORTED_VALUE_SIZE - PROTOCOL_OVERHEAD_MARGIN
			);
			assert_eq!(resp_kv.value, large_value);

			store
				.delete(
					"token".to_string(),
					DeleteObjectRequest {
						store_id: "store_id".to_string(),
						key_value: Some(resp_kv),
					},
				)
				.await
				.unwrap();
		};

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn list_orders_by_sort_order_desc() {
		let vss_db = "list_orders_by_sort_order_desc";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);

			for key in ["c_key", "a_key", "b_key"] {
				put_test_key(&store, "token", "store", key, None).await;
			}

			let resp = store
				.list_key_versions(
					"token".to_string(),
					ListKeyVersionsRequest {
						store_id: "store".to_string(),
						page_token: None,
						page_size: None,
						key_prefix: None,
					},
				)
				.await
				.unwrap();

			let keys: Vec<&str> = resp.key_versions.iter().map(|kv| kv.key.as_str()).collect();
			assert_eq!(keys, vec!["b_key", "a_key", "c_key"]);

			let mut all_keys = Vec::new();
			let mut token = None;
			loop {
				let page = store
					.list_key_versions(
						"token".to_string(),
						ListKeyVersionsRequest {
							store_id: "store".to_string(),
							page_token: token,
							page_size: Some(1),
							key_prefix: None,
						},
					)
					.await
					.unwrap();
				for kv in &page.key_versions {
					all_keys.push(kv.key.clone());
				}
				match page.next_page_token {
					Some(ref t) if !t.is_empty() => token = page.next_page_token,
					_ => break,
				}
			}
			assert_eq!(all_keys, vec!["b_key", "a_key", "c_key"]);
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn list_zero_page_size_should_return_only_global_version() {
		let vss_db = "list_zero_page_size_should_return_only_global_version";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);

			for i in 0..3 {
				put_test_key(&store, "token", "store", &format!("k{}", i), Some(i)).await;
			}

			let resp = store
				.list_key_versions(
					"token".to_string(),
					ListKeyVersionsRequest {
						store_id: "store".to_string(),
						page_token: None,
						page_size: Some(0),
						key_prefix: None,
					},
				)
				.await
				.unwrap();

			assert!(resp.key_versions.is_empty());
			assert_eq!(resp.global_version, Some(3));
			assert_eq!(resp.next_page_token.filter(|t| !t.is_empty()), None);
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn list_should_return_empty_page_token_when_exact_fit() {
		let vss_db = "list_should_return_empty_page_token_when_exact_fit";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);

			for i in 0..5 {
				put_test_key(&store, "token", "store", &format!("k{}", i), Some(i)).await;
			}

			let resp = store
				.list_key_versions(
					"token".to_string(),
					ListKeyVersionsRequest {
						store_id: "store".to_string(),
						page_token: None,
						page_size: Some(5),
						key_prefix: None,
					},
				)
				.await
				.unwrap();

			assert_eq!(resp.key_versions.len(), 5);
			assert_eq!(resp.global_version, Some(5));
			// can be empty string or None to signify end of items
			assert_eq!(resp.next_page_token.filter(|t| !t.is_empty()), None);
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[tokio::test]
	async fn list_should_return_empty_page_token_on_last_non_empty_page() {
		let vss_db = "list_should_return_empty_page_token_on_last_non_empty_page";
		let _ = drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await;

		{
			let store =
				PostgresPlaintextBackend::new(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db).await.unwrap();
			let (start, end) = store.migrate_vss_database(MIGRATIONS).await.unwrap();
			assert_eq!(start, MIGRATIONS_START);
			assert_eq!(end, MIGRATIONS_END);

			for i in 0..6 {
				put_test_key(&store, "token", "store", &format!("k{}", i), Some(i)).await;
			}

			let first_page = store
				.list_key_versions(
					"token".to_string(),
					ListKeyVersionsRequest {
						store_id: "store".to_string(),
						page_token: None,
						page_size: Some(5),
						key_prefix: None,
					},
				)
				.await
				.unwrap();

			assert_eq!(first_page.key_versions.len(), 5);
			assert_eq!(first_page.global_version, Some(6));
			assert!(first_page.next_page_token.as_ref().is_some_and(|token| !token.is_empty()));

			let second_page = store
				.list_key_versions(
					"token".to_string(),
					ListKeyVersionsRequest {
						store_id: "store".to_string(),
						page_token: first_page.next_page_token,
						page_size: Some(5),
						key_prefix: None,
					},
				)
				.await
				.unwrap();

			assert_eq!(second_page.key_versions.len(), 1);
			assert_eq!(second_page.next_page_token.filter(|t| !t.is_empty()), None);
			assert!(second_page.global_version.is_none());
		}

		drop_database(POSTGRES_ENDPOINT, DEFAULT_DB, vss_db, NoTls).await.unwrap();
	}

	#[test]
	fn page_token_roundtrips() {
		let token = encode_page_token(12345);
		assert_eq!(decode_page_token(&token).unwrap(), 12345);
	}

	#[test]
	fn page_token_has_expected_format() {
		let token = encode_page_token(42);
		assert_eq!(token, "42");
	}

	#[test]
	fn page_token_rejects_empty_input() {
		assert!(decode_page_token("").is_err());
	}

	#[test]
	fn page_token_rejects_non_numeric_sort_order() {
		assert!(decode_page_token("abc").is_err());
	}

	#[test]
	fn page_token_rejects_negative_sort_order() {
		for bad in ["-1", "-67", &i64::MIN.to_string()] {
			assert!(decode_page_token(bad).is_err());
		}
	}
}
