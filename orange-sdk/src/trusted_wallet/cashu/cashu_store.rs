use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::dyn_store::{DynStore, read_keys_bounded};
use async_trait::async_trait;
use cdk::cdk_database::WalletDatabase;
use cdk::wallet::types::WalletSaga;
use ldk_node::lightning::io;
use ldk_node::lightning::util::persist::KVStore;

use crate::trusted_wallet::TrustedError;
use cdk::mint_url::MintUrl;
use cdk::nuts::{
	CurrencyUnit, Id, KeySet, KeySetInfo, Keys, MintInfo, PublicKey, SpendingConditions, State,
};
use cdk::types::ProofInfo;
use cdk::util::hex;
use cdk::wallet::{
	MeltQuote, MintQuote,
	types::{Transaction, TransactionDirection, TransactionId},
};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use tokio::sync::Mutex;

// Constants for organizing data in the KV store
const CASHU_PRIMARY_KEY: &str = "cashu_wallet";

// Secondary keys for different data types
const MINTS_KEY: &str = "mints";
const MINT_KEYSETS_KEY: &str = "mint_keysets";
const MINT_QUOTES_KEY: &str = "mint_quotes";
const MELT_QUOTES_KEY: &str = "melt_quotes";
const KEYS_KEY: &str = "keys";
const PROOFS_KEY: &str = "proofs";
const PROOFS_BLOB_KEY: &str = "proof_set";
const PROOFS_SCHEMA_VERSION: u8 = 1;
const DERIVATION_COUNTERS_KEY: &str = "derivation_counters";
const KEYSET_COUNTERS_KEY: &str = "keyset_counters";
const TRANSACTIONS_KEY: &str = "transactions";
const KEYSETS_TABLE_KEY: &str = "keysets_table";
const KEYSET_U32_MAPPING_KEY: &str = "keyset_u32_mapping";
const SAGAS_KEY: &str = "sagas";
const PROOF_RESERVATIONS_KEY: &str = "proof_reservations";
const HAS_RECOVERED_KEY: &str = "has_recovered";
const MPP_MELT_QUOTES_KEY: &str = "mpp_melt_quotes";

#[derive(serde::Deserialize, serde::Serialize)]
struct ProofsBlob {
	schema_version: u8,
	proofs: Vec<ProofInfo>,
}

#[derive(serde::Serialize)]
struct ProofsBlobRef<'a> {
	schema_version: u8,
	proofs: &'a [ProofInfo],
}

/// Error type for database operations
#[derive(Debug)]
pub enum DatabaseError {
	/// Serialization error with details
	Serialization(String),
	/// I/O error from the underlying store
	Io(io::Error),
	/// Data not found in storage
	NotFound,
	/// Invalid data format encountered
	InvalidFormat,
	/// Duplicate entry error
	Duplicate,
}

impl std::fmt::Display for DatabaseError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			DatabaseError::Serialization(msg) => write!(f, "Serialization error: {}", msg),
			DatabaseError::Io(err) => write!(f, "IO error: {}", err),
			DatabaseError::NotFound => write!(f, "Data not found"),
			DatabaseError::InvalidFormat => write!(f, "Invalid data format"),
			DatabaseError::Duplicate => write!(f, "Duplicate entry"),
		}
	}
}

impl std::error::Error for DatabaseError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			DatabaseError::Io(err) => Some(err),
			_ => None,
		}
	}
}

impl From<io::Error> for DatabaseError {
	fn from(err: io::Error) -> Self {
		DatabaseError::Io(err)
	}
}

impl From<DatabaseError> for io::Error {
	fn from(err: DatabaseError) -> Self {
		match err {
			DatabaseError::Io(io_err) => io_err,
			other => io::Error::new(io::ErrorKind::Other, other.to_string()),
		}
	}
}

impl From<DatabaseError> for cdk::cdk_database::Error {
	fn from(err: DatabaseError) -> Self {
		match err {
			DatabaseError::Serialization(msg) => cdk::cdk_database::Error::Database(msg.into()),
			DatabaseError::Io(io_err) => {
				cdk::cdk_database::Error::Database(io_err.to_string().into())
			},
			DatabaseError::NotFound => {
				cdk::cdk_database::Error::Database("Data not found".to_string().into())
			},
			DatabaseError::InvalidFormat => {
				cdk::cdk_database::Error::Database("Invalid data format".to_string().into())
			},
			DatabaseError::Duplicate => cdk::cdk_database::Error::Duplicate,
		}
	}
}

/// A KV store-based implementation of the Cashu WalletDatabase trait
pub struct CashuKvDatabase {
	store: Arc<dyn DynStore>,
	keyset_counter_lock: Mutex<()>,
	records_mutation_lock: Mutex<()>,
	// This only serializes writers in this process. The whole-snapshot storage
	// format requires a single active wallet instance for a given store.
	proofs_mutation_lock: Mutex<()>,
	proofs_cache_needs_reload: AtomicBool,
	// In-memory caches for frequently accessed data
	mints_cache: Arc<RwLock<HashMap<MintUrl, Option<MintInfo>>>>,
	proofs_cache: Arc<RwLock<Vec<ProofInfo>>>,
}

impl Debug for CashuKvDatabase {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("CashuKvDatabase")
			.field("store", &"<KVStore>")
			.field("keyset_counter_lock", &self.keyset_counter_lock)
			.field("proofs_mutation_lock", &self.proofs_mutation_lock)
			.field("mints_cache", &self.mints_cache)
			.field("proofs_cache", &self.proofs_cache)
			.finish()
	}
}

impl CashuKvDatabase {
	/// Creates a new CashuKvDatabase instance with the provided KV store.
	///
	/// This constructor initializes the database and loads any existing data from
	/// the persistent storage into in-memory caches for improved performance.
	///
	/// # Arguments
	///
	/// * `store` - The key-value store backend for persistent storage
	///
	/// # Returns
	///
	/// Returns a `Result` containing the initialized database or a `DatabaseError` if
	/// initialization fails.
	pub(crate) async fn new(store: Arc<dyn DynStore>) -> Result<Self, DatabaseError> {
		let database = Self {
			store,
			keyset_counter_lock: Mutex::new(()),
			records_mutation_lock: Mutex::new(()),
			proofs_mutation_lock: Mutex::new(()),
			proofs_cache_needs_reload: AtomicBool::new(false),
			mints_cache: Arc::new(RwLock::new(HashMap::new())),
			proofs_cache: Arc::new(RwLock::new(Vec::new())),
		};

		database.migrate_transaction_ids().await?;

		// Initialize caches from persistent storage
		database.load_caches().await?;

		Ok(database)
	}

	// CDK 0.18 identifies saga transactions by saga ID instead of proof Ys.
	// Run before exposing the database to recovery. Copy before deleting so an
	// interrupted migration can resume; never overwrite a conflicting record.
	async fn migrate_transaction_ids(&self) -> Result<(), DatabaseError> {
		const MIGRATION_KEY: &str = "cdk_018_transaction_ids";
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, "", MIGRATION_KEY).await {
			Ok(data) if data == [1] => return Ok(()),
			Ok(_) => return Err(DatabaseError::InvalidFormat),
			Err(e) if e.kind() == io::ErrorKind::NotFound => {},
			Err(e) => return Err(e.into()),
		}
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY).await?;
		if keys.is_empty() {
			return Ok(());
		}
		for old_key in keys {
			let data =
				KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &old_key)
					.await?;
			if data.is_empty() {
				continue;
			}
			let transaction: Transaction = serde_json::from_slice(&data)
				.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
			let new_key = transaction.id().to_string();
			if old_key == new_key {
				continue;
			}
			if old_key != TransactionId::new(transaction.ys.clone()).to_string() {
				return Err(DatabaseError::InvalidFormat);
			}
			match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &new_key)
				.await
			{
				Ok(existing) => {
					let existing: Transaction = serde_json::from_slice(&existing)
						.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
					if existing != transaction {
						return Err(DatabaseError::Duplicate);
					}
				},
				Err(e) if e.kind() == io::ErrorKind::NotFound => {
					KVStore::write(
						self.store.as_ref(),
						CASHU_PRIMARY_KEY,
						TRANSACTIONS_KEY,
						&new_key,
						data,
					)
					.await?;
				},
				Err(e) => return Err(e.into()),
			}
			KVStore::remove(
				self.store.as_ref(),
				CASHU_PRIMARY_KEY,
				TRANSACTIONS_KEY,
				&old_key,
				false,
			)
			.await?;
		}
		// Mark complete only after every old key was removed. Remote stores then
		// avoid downloading the whole transaction history on each startup.
		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, "", MIGRATION_KEY, vec![1]).await?;
		Ok(())
	}

	async fn write_record<T: serde::Serialize>(
		&self, namespace: &str, key: &str, value: &T,
	) -> Result<(), cdk::cdk_database::Error> {
		let data =
			serde_json::to_vec(value).map_err(|e| DatabaseError::Serialization(e.to_string()))?;
		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, namespace, key, data)
			.await
			.map_err(DatabaseError::Io)?;
		Ok(())
	}

	async fn load_caches(&self) -> Result<(), DatabaseError> {
		// These use independent namespaces and can be restored concurrently. This
		// lets remote stores pipeline the requests while synchronous stores retain
		// their existing behavior.
		let (mints, proofs) =
			tokio::join!(self.load_mints_from_store(), self.load_proofs_from_store());

		*self.mints_cache.write().unwrap() = mints?;

		// Proof errors must not be hidden: presenting an empty cache for an unreadable
		// proof set could make the wallet report an incorrect balance.
		let proofs = proofs?;
		let mut cache = self.proofs_cache.write().unwrap();
		*cache = proofs;

		Ok(())
	}

	async fn load_mints_from_store(
		&self,
	) -> Result<HashMap<MintUrl, Option<MintInfo>>, DatabaseError> {
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY)
			.await
			.map_err(DatabaseError::Io)?;

		let mut mints = HashMap::with_capacity(keys.len());
		for key in keys {
			// Mint metadata shares this namespace under info_* keys.
			if !key.starts_with("mint_") {
				continue;
			}
			let data = KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &key)
				.await
				.map_err(DatabaseError::Io)?;

			if !data.is_empty() {
				let mint_url: MintUrl = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

				// Try to load mint info
				let mint_info = self.load_mint_info(&mint_url).await?;
				mints.insert(mint_url, mint_info);
			}
		}

		Ok(mints)
	}

	async fn load_proofs_from_store(&self) -> Result<Vec<ProofInfo>, DatabaseError> {
		let data = match KVStore::read(
			self.store.as_ref(),
			CASHU_PRIMARY_KEY,
			PROOFS_KEY,
			PROOFS_BLOB_KEY,
		)
		.await
		{
			Ok(data) if data.is_empty() => return Ok(Vec::new()),
			Ok(data) => data,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
			Err(e) => return Err(DatabaseError::Io(e)),
		};

		let blob: ProofsBlob = serde_json::from_slice(&data)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
		if blob.schema_version != PROOFS_SCHEMA_VERSION {
			return Err(DatabaseError::InvalidFormat);
		}
		Self::ensure_unique_proof_ys(&blob.proofs)?;

		Ok(blob.proofs)
	}

	// Caller holds proofs_mutation_lock. A successful read establishes the
	// authoritative snapshot after an error or cancellation during persistence.
	async fn reload_uncertain_proofs(&self) -> Result<(), DatabaseError> {
		if self.proofs_cache_needs_reload.load(Ordering::Relaxed) {
			let proofs = self.load_proofs_from_store().await?;
			*self.proofs_cache.write().unwrap() = proofs;
			self.proofs_cache_needs_reload.store(false, Ordering::Release);
		}
		Ok(())
	}

	// Reads can use a committed cache without waiting for the mutation mutex.
	// An in-flight or uncertain write still requires synchronization and reload.
	async fn read_proofs<T>(
		&self, read: impl FnOnce(&[ProofInfo]) -> T,
	) -> Result<T, DatabaseError> {
		{
			let cache = self.proofs_cache.read().unwrap();
			if !self.proofs_cache_needs_reload.load(Ordering::Acquire) {
				return Ok(read(&cache));
			}
		}
		let _lock = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		Ok(read(&self.proofs_cache.read().unwrap()))
	}

	async fn reserved_proofs(
		&self, operation_id: &uuid::Uuid,
	) -> Result<Vec<ProofInfo>, cdk::cdk_database::Error> {
		// 0.16's adapter kept ownership in a separate index. Retain that fallback
		// for in-flight operations, but explicit ownership always takes precedence.
		let legacy: Vec<String> = match KVStore::read(
			self.store.as_ref(),
			CASHU_PRIMARY_KEY,
			PROOF_RESERVATIONS_KEY,
			&operation_id.to_string(),
		)
		.await
		{
			Ok(data) => serde_json::from_slice(&data)
				.map_err(|e| DatabaseError::Serialization(e.to_string()))?,
			Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(e) => return Err(DatabaseError::Io(e).into()),
		};
		let proofs = self.proofs_cache.read().unwrap();
		Ok(proofs
			.iter()
			.filter(|proof| match proof.used_by_operation {
				Some(owner) => owner == *operation_id,
				None => legacy.contains(&hex::encode(proof.y.serialize())),
			})
			.cloned()
			.collect())
	}

	async fn persist_proofs(&self, proofs: &[ProofInfo]) -> Result<(), DatabaseError> {
		Self::ensure_unique_proof_ys(proofs)?;
		let blob = ProofsBlobRef { schema_version: PROOFS_SCHEMA_VERSION, proofs };
		let data =
			serde_json::to_vec(&blob).map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		// An interrupted write or lost acknowledgement leaves the commit uncertain.
		// Keep readers/writers from trusting the old cache until it is reloaded.
		self.proofs_cache_needs_reload.store(true, Ordering::Release);
		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, PROOFS_KEY, PROOFS_BLOB_KEY, data)
			.await
			.map_err(DatabaseError::Io)
	}

	fn ensure_unique_proof_ys(proofs: &[ProofInfo]) -> Result<(), DatabaseError> {
		let mut ys = HashSet::with_capacity(proofs.len());
		if proofs.iter().all(|proof| ys.insert(proof.y)) {
			Ok(())
		} else {
			Err(DatabaseError::Duplicate)
		}
	}

	async fn load_mint_info(&self, mint_url: &MintUrl) -> Result<Option<MintInfo>, DatabaseError> {
		let key = Self::generate_mint_info_key(mint_url);
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &key).await {
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let info: MintInfo = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(info))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e)),
		}
	}

	async fn save_mint_info(
		&self, mint_url: &MintUrl, mint_info: &MintInfo,
	) -> Result<(), DatabaseError> {
		let key = Self::generate_mint_info_key(mint_url);
		let data = serde_json::to_vec(mint_info)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)
	}

	fn update_proofs_cache(
		cache: &mut Vec<ProofInfo>, added: Vec<ProofInfo>, removed_ys: Vec<PublicKey>,
	) {
		// Reconstructed/legacy records may omit the NUT-13 index. Match CDK's
		// upsert behavior by preserving an index already committed for this proof.
		let mut indexes: HashMap<_, _> =
			cache.iter().filter_map(|p| p.derivation_index.map(|index| (p.y, index))).collect();
		let added: Vec<_> = added
			.into_iter()
			.map(|mut proof| {
				if let Some(index) = proof.derivation_index {
					indexes.insert(proof.y, index);
				} else {
					proof.derivation_index = indexes.get(&proof.y).copied();
				}
				proof
			})
			.collect();
		let mut added_ys = HashSet::new();
		let mut added_deduped = Vec::with_capacity(added.len());
		for proof in added.into_iter().rev() {
			if added_ys.insert(proof.y) {
				added_deduped.push(proof);
			}
		}
		added_deduped.reverse();

		let removed_ys: HashSet<_> = removed_ys.into_iter().collect();

		// Keep one proof per Y by replacing cached entries with the same Y before
		// appending the updated proof data.
		cache.retain(|proof| !added_ys.contains(&proof.y));
		cache.extend(added_deduped);

		// Remove proofs with matching Y values
		cache.retain(|proof| !removed_ys.contains(&proof.y));
	}

	fn generate_mint_key(mint_url: &MintUrl) -> String {
		// Generate a deterministic hash of the mint URL for use as a key
		let mut hasher = DefaultHasher::new();
		mint_url.to_string().hash(&mut hasher);
		let hash = hasher.finish();
		format!("mint_{:x}", hash)
	}

	fn generate_mint_info_key(mint_url: &MintUrl) -> String {
		// Generate a deterministic hash for mint info key
		let mut hasher = DefaultHasher::new();
		mint_url.to_string().hash(&mut hasher);
		let hash = hasher.finish();
		format!("info_{:x}", hash)
	}

	fn generate_mint_keysets_key(mint_url: &MintUrl) -> String {
		// Generate a deterministic hash for mint keysets key
		let mut hasher = DefaultHasher::new();
		mint_url.to_string().hash(&mut hasher);
		let hash = hasher.finish();
		format!("keysets_{:x}", hash)
	}
}

#[async_trait]
impl WalletDatabase<cdk::cdk_database::Error> for CashuKvDatabase {
	async fn add_mint(
		&self, mint_url: MintUrl, mint_info: Option<MintInfo>,
	) -> Result<(), cdk::cdk_database::Error> {
		// Save mint URL using hashed key
		let mint_key = Self::generate_mint_key(&mint_url);
		let mint_data = serde_json::to_vec(&mint_url)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &mint_key, mint_data)
			.await
			.map_err(DatabaseError::Io)?;

		// Save mint info if provided
		if let Some(info) = &mint_info {
			self.save_mint_info(&mint_url, info).await?;
		}

		// Update cache
		{
			let mut cache = self.mints_cache.write().unwrap();
			cache.insert(mint_url, mint_info);
		}

		Ok(())
	}

	async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), cdk::cdk_database::Error> {
		let mint_key = Self::generate_mint_key(&mint_url);

		// Remove mint URL by writing empty data
		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &mint_key, false)
			.await
			.map_err(DatabaseError::Io)?;

		// Remove mint info
		let info_key = Self::generate_mint_info_key(&mint_url);
		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, MINTS_KEY, &info_key, false)
			.await
			.map_err(DatabaseError::Io)?;

		// Remove mint keysets
		let keysets_key = Self::generate_mint_keysets_key(&mint_url);
		KVStore::remove(
			self.store.as_ref(),
			CASHU_PRIMARY_KEY,
			MINT_KEYSETS_KEY,
			&keysets_key,
			false,
		)
		.await
		.map_err(DatabaseError::Io)?;

		// Update cache
		{
			let mut cache = self.mints_cache.write().unwrap();
			cache.remove(&mint_url);
		}

		Ok(())
	}

	async fn get_mint(
		&self, mint_url: MintUrl,
	) -> Result<Option<MintInfo>, cdk::cdk_database::Error> {
		// Check cache first
		{
			let cache = self.mints_cache.read().unwrap();
			if let Some(mint_info) = cache.get(&mint_url) {
				return Ok(mint_info.clone());
			}
		}

		// Load from storage
		self.load_mint_info(&mint_url).await.map_err(Into::into)
	}

	async fn get_mints(
		&self,
	) -> Result<HashMap<MintUrl, Option<MintInfo>>, cdk::cdk_database::Error> {
		let cache = self.mints_cache.read().unwrap();
		Ok(cache.clone())
	}

	async fn update_mint_url(
		&self, old_mint_url: MintUrl, new_mint_url: MintUrl,
	) -> Result<(), cdk::cdk_database::Error> {
		// Get the mint info from the old URL
		let mint_info = self.get_mint(old_mint_url.clone()).await?;

		// Get the mint keysets from the old URL
		let mint_keysets = self.get_mint_keysets(old_mint_url.clone()).await?;

		// Add with new URL
		self.add_mint(new_mint_url.clone(), mint_info).await?;

		// Add keysets if they exist
		if let Some(keysets) = mint_keysets {
			self.add_mint_keysets(new_mint_url, keysets).await?;
		}

		// Remove old URL (this will remove mint, mint_info, and mint_keysets)
		self.remove_mint(old_mint_url).await?;

		Ok(())
	}

	async fn add_mint_keysets(
		&self, mint_url: MintUrl, keysets: Vec<KeySetInfo>,
	) -> Result<(), cdk::cdk_database::Error> {
		let mut existing_u32 = false;
		let mut updated_keysets = Vec::new();

		for keyset in keysets {
			// Check if keyset already exists in individual keysets table
			let keyset_key = format!("keyset_{}", keyset.id);
			let existing_keyset = match KVStore::read(
				self.store.as_ref(),
				CASHU_PRIMARY_KEY,
				KEYSETS_TABLE_KEY,
				&keyset_key,
			)
			.await
			{
				Ok(data) if !data.is_empty() => {
					let existing: KeySetInfo = serde_json::from_slice(&data)
						.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
					Some(existing)
				},
				_ => None,
			};

			// Check u32 mapping for conflicts
			let u32_key = format!("u32_{}", u32::from(keyset.id));
			match KVStore::read(
				self.store.as_ref(),
				CASHU_PRIMARY_KEY,
				KEYSET_U32_MAPPING_KEY,
				&u32_key,
			)
			.await
			{
				Ok(data) if !data.is_empty() => {
					let existing_id_str = String::from_utf8(data.to_vec())
						.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
					let existing_id = Id::from_str(&existing_id_str)
						.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

					if existing_id != keyset.id {
						existing_u32 = true;
						break;
					}
				},
				_ => {
					// No existing mapping, create one
					let id_data = keyset.id.to_string().as_bytes().to_vec();
					KVStore::write(
						self.store.as_ref(),
						CASHU_PRIMARY_KEY,
						KEYSET_U32_MAPPING_KEY,
						&u32_key,
						id_data,
					)
					.await
					.map_err(DatabaseError::Io)?;
				},
			}

			// Handle keyset data - merge or create new
			let final_keyset = if let Some(mut existing_keyset) = existing_keyset {
				// Update fields from new keyset
				existing_keyset.active = keyset.active;
				existing_keyset.input_fee_ppk = keyset.input_fee_ppk;
				existing_keyset
			} else {
				keyset.clone()
			};

			// Store individual keyset
			let keyset_data = serde_json::to_vec(&final_keyset)
				.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
			KVStore::write(
				self.store.as_ref(),
				CASHU_PRIMARY_KEY,
				KEYSETS_TABLE_KEY,
				&keyset_key,
				keyset_data,
			)
			.await
			.map_err(DatabaseError::Io)?;

			updated_keysets.push(final_keyset);
		}

		// If there was a u32 conflict, rollback all changes
		if existing_u32 {
			// Log warning: Keyset already exists for keyset id
			return Err(DatabaseError::Duplicate.into());
		}

		// Update the mint keysets association
		let key = Self::generate_mint_keysets_key(&mint_url);

		// Get existing mint keysets
		let mut all_mint_keysets =
			self.get_mint_keysets(mint_url.clone()).await?.unwrap_or_default();

		// Merge with new keysets (replace existing ones with same ID)
		for new_keyset in updated_keysets {
			if let Some(existing_pos) = all_mint_keysets.iter().position(|k| k.id == new_keyset.id)
			{
				all_mint_keysets[existing_pos] = new_keyset;
			} else {
				all_mint_keysets.push(new_keyset);
			}
		}

		let data = serde_json::to_vec(&all_mint_keysets)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, MINT_KEYSETS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn get_mint_keysets(
		&self, mint_url: MintUrl,
	) -> Result<Option<Vec<KeySetInfo>>, cdk::cdk_database::Error> {
		let key = Self::generate_mint_keysets_key(&mint_url);

		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MINT_KEYSETS_KEY, &key).await {
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let keysets: Vec<KeySetInfo> = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(keysets))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn get_keyset_by_id(
		&self, keyset_id: &Id,
	) -> Result<Option<KeySetInfo>, cdk::cdk_database::Error> {
		// Read directly from the dedicated KEYSETS_TABLE keyed by the keyset ID for efficiency
		let key = format!("keyset_{}", keyset_id);
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYSETS_TABLE_KEY, &key).await {
			Ok(data) if !data.is_empty() => {
				let keyset: KeySetInfo = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(keyset))
			},
			Ok(_) => Ok(None),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn add_mint_quote(&self, mut quote: MintQuote) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		if let Some(existing) = self.get_mint_quote(&quote.id).await? {
			if existing.version != quote.version {
				return Err(cdk::cdk_database::Error::ConcurrentUpdate);
			}
			quote.version = quote.version.wrapping_add(1);
		}
		self.write_record(MINT_QUOTES_KEY, &quote.id, &quote).await
	}

	async fn get_mint_quote(
		&self, quote_id: &str,
	) -> Result<Option<MintQuote>, cdk::cdk_database::Error> {
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MINT_QUOTES_KEY, quote_id).await
		{
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let quote: MintQuote = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(quote))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, cdk::cdk_database::Error> {
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, MINT_QUOTES_KEY)
			.await
			.map_err(DatabaseError::Io)?;

		let records =
			read_keys_bounded(Arc::clone(&self.store), CASHU_PRIMARY_KEY, MINT_QUOTES_KEY, keys)
				.await
				.map_err(DatabaseError::Io)?;
		let mut quotes = Vec::with_capacity(records.len());
		for (_, data) in records {
			if !data.is_empty() {
				let quote: MintQuote = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				quotes.push(quote);
			}
		}

		Ok(quotes)
	}

	async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		// Mark as removed by writing empty data
		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, MINT_QUOTES_KEY, quote_id, false)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn add_melt_quote(&self, mut quote: MeltQuote) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		if let Some(existing) = self.get_melt_quote(&quote.id).await? {
			if existing.version != quote.version {
				return Err(cdk::cdk_database::Error::ConcurrentUpdate);
			}
			quote.version = quote.version.wrapping_add(1);
			quote.payment_proof = quote.payment_proof.or(existing.payment_proof);
		}
		self.write_record(MELT_QUOTES_KEY, &quote.id, &quote).await
	}

	async fn get_melt_quote(
		&self, quote_id: &str,
	) -> Result<Option<MeltQuote>, cdk::cdk_database::Error> {
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MELT_QUOTES_KEY, quote_id).await
		{
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let quote: MeltQuote = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(quote))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, cdk::cdk_database::Error> {
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, MELT_QUOTES_KEY)
			.await
			.map_err(DatabaseError::Io)?;

		let mut quotes = Vec::with_capacity(keys.len());
		for key in keys {
			let data = KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, MELT_QUOTES_KEY, &key)
				.await
				.map_err(DatabaseError::Io)?;

			if !data.is_empty() {
				let quote: MeltQuote = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				quotes.push(quote);
			}
		}

		Ok(quotes)
	}

	async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, MELT_QUOTES_KEY, quote_id, false)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn add_keys(&self, keyset: KeySet) -> Result<(), cdk::cdk_database::Error> {
		keyset.verify_id().map_err(|e| cdk::cdk_database::Error::Database(e.to_string().into()))?;

		if self.get_keys(&keyset.id).await?.is_some() {
			return Ok(());
		}

		let key = keyset.id.to_string();
		let data =
			serde_json::to_vec(&keyset).map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn get_keys(&self, id: &Id) -> Result<Option<Keys>, cdk::cdk_database::Error> {
		let key = id.to_string();

		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYS_KEY, &key).await {
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let keyset: KeySet = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(keyset.keys))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn remove_keys(&self, id: &Id) -> Result<(), cdk::cdk_database::Error> {
		let key = id.to_string();

		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYS_KEY, &key, false)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn update_proofs(
		&self, added: Vec<ProofInfo>, removed_ys: Vec<PublicKey>,
	) -> Result<(), cdk::cdk_database::Error> {
		let _guard = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		let (updated_proofs, changed) = {
			let committed_proofs = self.proofs_cache.read().unwrap();
			let mut updated_proofs = committed_proofs.clone();
			Self::update_proofs_cache(&mut updated_proofs, added, removed_ys);
			let changed = updated_proofs != *committed_proofs;
			(updated_proofs, changed)
		};

		if changed {
			self.persist_proofs(&updated_proofs).await?;
			*self.proofs_cache.write().unwrap() = updated_proofs;
			self.proofs_cache_needs_reload.store(false, Ordering::Release);
		}

		Ok(())
	}

	async fn get_proofs(
		&self, mint_url: Option<MintUrl>, unit: Option<CurrencyUnit>, state: Option<Vec<State>>,
		spending_conditions: Option<Vec<SpendingConditions>>,
	) -> Result<Vec<ProofInfo>, cdk::cdk_database::Error> {
		let mut filtered_proofs = self.read_proofs(|cache| cache.to_vec()).await?;

		// Apply filters
		if let Some(mint_url) = mint_url {
			filtered_proofs.retain(|proof| proof.mint_url == mint_url);
		}

		if let Some(unit) = unit {
			filtered_proofs.retain(|proof| proof.unit == unit);
		}

		if let Some(states) = state {
			filtered_proofs.retain(|proof| states.contains(&proof.state));
		}

		if let Some(conditions) = spending_conditions {
			filtered_proofs.retain(|proof| {
				proof
					.spending_condition
					.as_ref()
					.map(|sc| conditions.contains(sc))
					.unwrap_or(conditions.is_empty())
			});
		}

		Ok(filtered_proofs)
	}

	async fn get_balance(
		&self, mint_url: Option<MintUrl>, unit: Option<CurrencyUnit>, state: Option<Vec<State>>,
	) -> Result<u64, cdk::cdk_database::Error> {
		let proofs = self.get_proofs(mint_url, unit, state, None).await?;
		Ok(proofs.iter().map(|p| u64::from(p.proof.amount)).sum())
	}

	async fn update_proofs_state(
		&self, ys: Vec<PublicKey>, state: State,
	) -> Result<(), cdk::cdk_database::Error> {
		let _guard = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		let ys: HashSet<_> = ys.into_iter().collect();
		let mut updated_proofs = self.proofs_cache.read().unwrap().clone();
		let mut changed = false;
		for proof in &mut updated_proofs {
			if ys.contains(&proof.y) && proof.state != state {
				proof.state = state;
				changed = true;
			}
		}

		if changed {
			self.persist_proofs(&updated_proofs).await?;
			*self.proofs_cache.write().unwrap() = updated_proofs;
			self.proofs_cache_needs_reload.store(false, Ordering::Release);
		}

		Ok(())
	}

	async fn increment_keyset_counter(
		&self, keyset_id: &Id, count: u32,
	) -> Result<u32, cdk::cdk_database::Error> {
		let _lock = self.keyset_counter_lock.lock().await;
		let key = keyset_id.to_string();

		// Read current counter
		let current_count =
			match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYSET_COUNTERS_KEY, &key)
				.await
			{
				Ok(data) => serde_json::from_slice::<u32>(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?,
				Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
				Err(e) => return Err(DatabaseError::Io(e).into()),
			};

		let new_count = current_count.checked_add(count).ok_or(DatabaseError::InvalidFormat)?;

		// Write back updated counter
		let data = serde_json::to_vec(&new_count)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, KEYSET_COUNTERS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(new_count)
	}

	async fn increment_derivation_counter(
		&self, namespace: &str, count: u32,
	) -> Result<u32, cdk::cdk_database::Error> {
		let _lock = self.keyset_counter_lock.lock().await;
		// Encode arbitrary CDK namespaces as valid KVStore keys.
		let key = hex::encode(namespace.as_bytes());
		let current = match KVStore::read(
			self.store.as_ref(),
			CASHU_PRIMARY_KEY,
			DERIVATION_COUNTERS_KEY,
			&key,
		)
		.await
		{
			Ok(data) => serde_json::from_slice::<u32>(&data)
				.map_err(|e| DatabaseError::Serialization(e.to_string()))?,
			Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
			Err(e) => return Err(DatabaseError::Io(e).into()),
		};
		let next = current.checked_add(count).ok_or(DatabaseError::InvalidFormat)?;
		let data =
			serde_json::to_vec(&next).map_err(|e| DatabaseError::Serialization(e.to_string()))?;
		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, DERIVATION_COUNTERS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;
		Ok(next)
	}

	async fn add_transaction(
		&self, transaction: Transaction,
	) -> Result<(), cdk::cdk_database::Error> {
		let key = transaction.id().to_string();
		let data = serde_json::to_vec(&transaction)
			.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn get_transaction(
		&self, transaction_id: TransactionId,
	) -> Result<Option<Transaction>, cdk::cdk_database::Error> {
		let key = transaction_id.to_string();

		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &key).await {
			Ok(data) => {
				if data.is_empty() {
					return Ok(None);
				}
				let transaction: Transaction = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(transaction))
			},
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn list_transactions(
		&self, mint_url: Option<MintUrl>, direction: Option<TransactionDirection>,
		unit: Option<CurrencyUnit>,
	) -> Result<Vec<Transaction>, cdk::cdk_database::Error> {
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY)
			.await
			.map_err(DatabaseError::Io)?;

		let mut transactions = Vec::with_capacity(keys.len());
		for key in keys {
			let data =
				KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &key)
					.await
					.map_err(DatabaseError::Io)?;

			if !data.is_empty() {
				let transaction: Transaction = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;

				// Apply filters
				let mut include = true;

				if let Some(mint_url) = &mint_url {
					if transaction.mint_url != *mint_url {
						include = false;
					}
				}

				if let Some(direction) = direction {
					if transaction.direction != direction {
						include = false;
					}
				}

				if let Some(ref unit) = unit {
					if transaction.unit != *unit {
						include = false;
					}
				}

				if include {
					transactions.push(transaction);
				}
			}
		}

		Ok(transactions)
	}

	async fn remove_transaction(
		&self, transaction_id: TransactionId,
	) -> Result<(), cdk::cdk_database::Error> {
		let key = transaction_id.to_string();

		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &key, false)
			.await
			.map_err(DatabaseError::Io)?;

		Ok(())
	}

	async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, cdk::cdk_database::Error> {
		let all_quotes = self.get_mint_quotes().await?;
		Ok(all_quotes
			.into_iter()
			.filter(|q| q.amount_issued == cdk::Amount::ZERO || q.payment_method.is_bolt12())
			.collect())
	}

	async fn get_proofs_by_ys(
		&self, ys: Vec<PublicKey>,
	) -> Result<Vec<ProofInfo>, cdk::cdk_database::Error> {
		Ok(self
			.read_proofs(|cache| cache.iter().filter(|p| ys.contains(&p.y)).cloned().collect())
			.await?)
	}

	async fn add_saga(&self, saga: WalletSaga) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		let key = saga.id.to_string();
		let data =
			serde_json::to_vec(&saga).map_err(|e| DatabaseError::Serialization(e.to_string()))?;
		KVStore::write(self.store.as_ref(), CASHU_PRIMARY_KEY, SAGAS_KEY, &key, data)
			.await
			.map_err(DatabaseError::Io)?;
		Ok(())
	}

	async fn get_saga(
		&self, id: &uuid::Uuid,
	) -> Result<Option<WalletSaga>, cdk::cdk_database::Error> {
		let key = id.to_string();
		match KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, SAGAS_KEY, &key).await {
			Ok(data) if !data.is_empty() => {
				let saga: WalletSaga = serde_json::from_slice(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				Ok(Some(saga))
			},
			Ok(_) => Ok(None),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn update_saga(&self, saga: WalletSaga) -> Result<bool, cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		let Some(existing) = self.get_saga(&saga.id).await? else {
			return Ok(false);
		};
		// Unlike quote updates, CDK increments a saga's version before calling us.
		if existing.version.checked_add(1) != Some(saga.version) {
			return Ok(false);
		}
		self.write_record(SAGAS_KEY, &saga.id.to_string(), &saga).await?;
		Ok(true)
	}

	async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		let key = id.to_string();
		KVStore::remove(self.store.as_ref(), CASHU_PRIMARY_KEY, SAGAS_KEY, &key, false)
			.await
			.map_err(DatabaseError::Io)?;
		Ok(())
	}

	async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, cdk::cdk_database::Error> {
		let keys = KVStore::list(self.store.as_ref(), CASHU_PRIMARY_KEY, SAGAS_KEY)
			.await
			.map_err(DatabaseError::Io)?;
		let mut sagas = Vec::new();
		for key in keys {
			let data = KVStore::read(self.store.as_ref(), CASHU_PRIMARY_KEY, SAGAS_KEY, &key)
				.await
				.map_err(DatabaseError::Io)?;
			if !data.is_empty() {
				let saga = serde_json::from_slice::<WalletSaga>(&data)
					.map_err(|e| DatabaseError::Serialization(e.to_string()))?;
				sagas.push(saga);
			}
		}
		Ok(sagas)
	}

	async fn reserve_proofs(
		&self, ys: Vec<PublicKey>, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		if ys.is_empty() {
			return Ok(());
		}
		let _lock = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		let mut proofs = self.proofs_cache.read().unwrap().clone();
		// Selection happens before this lock is acquired. Reject a stale selection
		// in its entirety if another operation has removed any requested proof.
		let requested: HashSet<_> = ys.iter().copied().collect();
		if requested.len() != ys.len()
			|| proofs.iter().filter(|p| requested.contains(&p.y)).count() != ys.len()
		{
			return Err(cdk::cdk_database::Error::ProofNotUnspent);
		}
		for proof in proofs.iter_mut().filter(|p| requested.contains(&p.y)) {
			if proof.used_by_operation.is_some_and(|owner| owner != *operation_id)
				|| !matches!(proof.state, State::Unspent | State::Reserved)
			{
				return Err(cdk::cdk_database::Error::ProofNotUnspent);
			}
			if proof.state == State::Reserved && proof.used_by_operation.is_none() {
				// Old adapters kept ownership only in proof_reservations. Do not
				// steal a reservation just because its inline owner is absent.
				if !self.reserved_proofs(operation_id).await?.iter().any(|p| p.y == proof.y) {
					return Err(cdk::cdk_database::Error::ProofNotUnspent);
				}
			}
			proof.state = State::Reserved;
			proof.used_by_operation = Some(*operation_id);
		}
		self.persist_proofs(&proofs).await?;
		*self.proofs_cache.write().unwrap() = proofs;
		self.proofs_cache_needs_reload.store(false, Ordering::Release);
		Ok(())
	}

	async fn release_proofs(
		&self, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		let reserved = self.reserved_proofs(operation_id).await?;
		let mut proofs = self.proofs_cache.read().unwrap().clone();
		for proof in &mut proofs {
			if reserved.iter().any(|p| p.y == proof.y)
				&& matches!(proof.state, State::Reserved | State::Pending)
			{
				proof.state = State::Unspent;
				proof.used_by_operation = None;
			}
		}
		self.persist_proofs(&proofs).await?;
		*self.proofs_cache.write().unwrap() = proofs;
		self.proofs_cache_needs_reload.store(false, Ordering::Release);
		KVStore::remove(
			self.store.as_ref(),
			CASHU_PRIMARY_KEY,
			PROOF_RESERVATIONS_KEY,
			&operation_id.to_string(),
			false,
		)
		.await
		.map_err(DatabaseError::Io)?;
		Ok(())
	}

	async fn get_reserved_proofs(
		&self, operation_id: &uuid::Uuid,
	) -> Result<Vec<ProofInfo>, cdk::cdk_database::Error> {
		let _lock = self.proofs_mutation_lock.lock().await;
		self.reload_uncertain_proofs().await?;
		self.reserved_proofs(operation_id).await
	}

	async fn reserve_melt_quote(
		&self, quote_id: &str, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		if let Some(mut quote) = self.get_melt_quote(quote_id).await? {
			if quote.used_by_operation.is_some() {
				return Err(cdk::cdk_database::Error::QuoteAlreadyInUse);
			}
			quote.used_by_operation = Some(operation_id.to_string());
			self.write_record(MELT_QUOTES_KEY, &quote.id, &quote).await?;
		} else {
			return Err(cdk::cdk_database::Error::UnknownQuote);
		}
		Ok(())
	}

	async fn release_melt_quote(
		&self, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		let quotes = self.get_melt_quotes().await?;
		let op_str = operation_id.to_string();
		for mut quote in quotes {
			if quote.used_by_operation.as_deref() == Some(&op_str) {
				quote.used_by_operation = None;
				self.write_record(MELT_QUOTES_KEY, &quote.id, &quote).await?;
			}
		}
		Ok(())
	}

	async fn reserve_mint_quote(
		&self, quote_id: &str, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		if let Some(mut quote) = self.get_mint_quote(quote_id).await? {
			if quote.used_by_operation.is_some() {
				return Err(cdk::cdk_database::Error::QuoteAlreadyInUse);
			}
			quote.used_by_operation = Some(operation_id.to_string());
			self.write_record(MINT_QUOTES_KEY, &quote.id, &quote).await?;
		} else {
			return Err(cdk::cdk_database::Error::UnknownQuote);
		}
		Ok(())
	}

	async fn release_mint_quote(
		&self, operation_id: &uuid::Uuid,
	) -> Result<(), cdk::cdk_database::Error> {
		let _lock = self.records_mutation_lock.lock().await;
		let quotes = self.get_mint_quotes().await?;
		let op_str = operation_id.to_string();
		for mut quote in quotes {
			if quote.used_by_operation.as_deref() == Some(&op_str) {
				quote.used_by_operation = None;
				self.write_record(MINT_QUOTES_KEY, &quote.id, &quote).await?;
			}
		}
		Ok(())
	}

	async fn kv_read(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> Result<Option<Vec<u8>>, cdk::cdk_database::Error> {
		match KVStore::read(self.store.as_ref(), primary_namespace, secondary_namespace, key).await
		{
			Ok(data) if !data.is_empty() => Ok(Some(data.to_vec())),
			Ok(_) => Ok(None),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(DatabaseError::Io(e).into()),
		}
	}

	async fn kv_list(
		&self, primary_namespace: &str, secondary_namespace: &str,
	) -> Result<Vec<String>, cdk::cdk_database::Error> {
		KVStore::list(self.store.as_ref(), primary_namespace, secondary_namespace)
			.await
			.map_err(|e| DatabaseError::Io(e).into())
	}

	async fn kv_write(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str, value: &[u8],
	) -> Result<(), cdk::cdk_database::Error> {
		KVStore::write(
			self.store.as_ref(),
			primary_namespace,
			secondary_namespace,
			key,
			value.to_vec(),
		)
		.await
		.map_err(|e| DatabaseError::Io(e).into())
	}

	async fn kv_remove(
		&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
	) -> Result<(), cdk::cdk_database::Error> {
		KVStore::remove(self.store.as_ref(), primary_namespace, secondary_namespace, key, false)
			.await
			.map_err(|e| DatabaseError::Io(e).into())
	}

	// P2PK signing keys are not used by orange-sdk. The stubs below trip a debug assert if
	// anything (orange-sdk or cdk internals) ever exercises them, so we notice before silently
	// losing key material; release builds keep the safe defaults.
	async fn add_p2pk_key(
		&self, _pubkey: &PublicKey, _derivation_path: ldk_node::bitcoin::bip32::DerivationPath,
		_derivation_index: u32,
	) -> Result<(), cdk::cdk_database::Error> {
		debug_assert!(false, "orange-sdk does not support P2PK keys: add_p2pk_key called");
		Ok(())
	}

	async fn get_p2pk_key(
		&self, _pubkey: &PublicKey,
	) -> Result<Option<cdk::wallet::types::P2PKSigningKey>, cdk::cdk_database::Error> {
		debug_assert!(false, "orange-sdk does not support P2PK keys: get_p2pk_key called");
		Ok(None)
	}

	async fn list_p2pk_keys(
		&self,
	) -> Result<Vec<cdk::wallet::types::P2PKSigningKey>, cdk::cdk_database::Error> {
		debug_assert!(false, "orange-sdk does not support P2PK keys: list_p2pk_keys called");
		Ok(Vec::new())
	}

	async fn latest_p2pk(
		&self,
	) -> Result<Option<cdk::wallet::types::P2PKSigningKey>, cdk::cdk_database::Error> {
		debug_assert!(false, "orange-sdk does not support P2PK keys: latest_p2pk called");
		Ok(None)
	}
}

pub(super) async fn read_has_recovered(store: &Arc<dyn DynStore>) -> Result<bool, TrustedError> {
	match KVStore::read(store.as_ref(), CASHU_PRIMARY_KEY, "", HAS_RECOVERED_KEY).await {
		Ok(data) => {
			if data.is_empty() {
				return Ok(false);
			}
			Ok(data[0] != 0)
		},
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
		Err(e) => Err(TrustedError::IOError(e)),
	}
}

pub(super) async fn write_has_recovered(
	store: &Arc<dyn DynStore>, has_recovered: bool,
) -> Result<(), TrustedError> {
	let data = vec![if has_recovered { 1 } else { 0 }];

	KVStore::write(store.as_ref(), CASHU_PRIMARY_KEY, "", HAS_RECOVERED_KEY, data)
		.await
		.map_err(TrustedError::IOError)
}

pub(super) async fn read_mpp_quote_ids(
	store: &Arc<dyn DynStore>,
) -> Result<HashSet<String>, TrustedError> {
	match KVStore::read(store.as_ref(), CASHU_PRIMARY_KEY, "", MPP_MELT_QUOTES_KEY).await {
		Ok(data) => {
			if data.is_empty() {
				return Ok(HashSet::new());
			}
			serde_json::from_slice(&data).map_err(|e| {
				TrustedError::Other(format!("Failed to deserialize MPP melt quote IDs: {e}"))
			})
		},
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
		Err(e) => Err(TrustedError::IOError(e)),
	}
}

pub(super) async fn write_mpp_quote_ids(
	store: &Arc<dyn DynStore>, ids: &HashSet<String>,
) -> Result<(), TrustedError> {
	let data = serde_json::to_vec(ids)
		.map_err(|e| TrustedError::Other(format!("Failed to serialize MPP melt quote IDs: {e}")))?;

	KVStore::write(store.as_ref(), CASHU_PRIMARY_KEY, "", MPP_MELT_QUOTES_KEY, data)
		.await
		.map_err(TrustedError::IOError)
}

#[cfg(test)]
mod tests {
	use super::*;
	use cdk::Amount;
	use cdk::nuts::Proof;
	use cdk::secret::Secret;
	use ldk_node::lightning::util::persist::{PageToken, PaginatedKVStore, PaginatedListResponse};
	use std::future::ready;
	use std::sync::Mutex as StdMutex;
	use std::sync::atomic::{AtomicBool, Ordering};

	#[derive(Default)]
	struct ProofTestStore {
		proof_blob: Arc<StdMutex<Option<Vec<u8>>>>,
		fail_next_proof_write: Arc<AtomicBool>,
	}

	impl ProofTestStore {
		fn is_proof_blob(primary: &str, secondary: &str, key: &str) -> bool {
			primary == CASHU_PRIMARY_KEY && secondary == PROOFS_KEY && key == PROOFS_BLOB_KEY
		}

		fn set_proof_blob(&self, blob: &ProofsBlob) {
			*self.proof_blob.lock().unwrap() = Some(serde_json::to_vec(blob).unwrap());
		}

		fn set_raw_proof_blob(&self, blob: Vec<u8>) {
			*self.proof_blob.lock().unwrap() = Some(blob);
		}

		fn fail_next_proof_write(&self) {
			self.fail_next_proof_write.store(true, Ordering::SeqCst);
		}
	}

	impl KVStore for ProofTestStore {
		fn read(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str,
		) -> impl std::future::Future<Output = Result<Vec<u8>, io::Error>> + Send + 'static
		{
			let blob = if Self::is_proof_blob(primary_namespace, secondary_namespace, key) {
				self.proof_blob.lock().unwrap().clone()
			} else {
				None
			};
			ready(blob.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "key not found")))
		}

		fn write(
			&self, primary_namespace: &str, secondary_namespace: &str, key: &str, buf: Vec<u8>,
		) -> impl std::future::Future<Output = Result<(), io::Error>> + Send + 'static {
			let is_proof_blob = Self::is_proof_blob(primary_namespace, secondary_namespace, key);
			assert!(is_proof_blob, "unexpected non-proof write");

			let proof_blob = Arc::clone(&self.proof_blob);
			let fail_next_proof_write = Arc::clone(&self.fail_next_proof_write);
			async move {
				// Make concurrent database updates overlap if they are not correctly locked.
				tokio::task::yield_now().await;
				if fail_next_proof_write.swap(false, Ordering::SeqCst) {
					return Err(io::Error::new(io::ErrorKind::Other, "injected write failure"));
				}
				*proof_blob.lock().unwrap() = Some(buf);
				Ok(())
			}
		}

		fn remove(
			&self, _primary_namespace: &str, _secondary_namespace: &str, _key: &str, _lazy: bool,
		) -> impl std::future::Future<Output = Result<(), io::Error>> + Send + 'static {
			ready(Ok(()))
		}

		fn list(
			&self, _primary_namespace: &str, _secondary_namespace: &str,
		) -> impl std::future::Future<Output = Result<Vec<String>, io::Error>> + Send + 'static
		{
			ready(Ok(Vec::new()))
		}
	}

	impl PaginatedKVStore for ProofTestStore {
		fn list_paginated(
			&self, _primary_namespace: &str, _secondary_namespace: &str,
			_page_token: Option<PageToken>,
		) -> impl std::future::Future<Output = Result<PaginatedListResponse, io::Error>> + Send + 'static
		{
			ready(Ok(PaginatedListResponse { keys: Vec::new(), next_page_token: None }))
		}
	}

	pub(super) fn proof_info(secret: &str, amount: u64) -> ProofInfo {
		let proof = Proof::new(
			Amount::from(amount),
			Id::from_str("009a1f293253e41e").unwrap(),
			Secret::new(secret),
			PublicKey::from_str(
				"024369d2d22a80ecf78f3937da9d5f30c1b9f74f0c32684d583cca0fa6a61cdcfc",
			)
			.unwrap(),
		);

		ProofInfo::new(
			proof,
			MintUrl::from_str("https://mint.example.com").unwrap(),
			State::Unspent,
			CurrencyUnit::Sat,
		)
		.unwrap()
	}

	async fn all_proofs(database: &CashuKvDatabase) -> Vec<ProofInfo> {
		database.get_proofs(None, None, None, None).await.unwrap()
	}

	pub(super) fn migration_store() -> (std::path::PathBuf, Arc<dyn DynStore>) {
		let path = std::env::temp_dir()
			// PIDs can repeat across sandbox namespaces sharing this directory.
			.join(format!("orange-cdk-migration-{}", uuid::Uuid::new_v4()));
		let store = ldk_node::io::sqlite_store::SqliteStore::new(
			path.clone(),
			Some("orange.sqlite".into()),
			None,
		)
		.unwrap();
		(path, Arc::new(store))
	}

	// This is the JSON shape written by CDK 0.16, deliberately without status.
	fn legacy_transaction() -> serde_json::Value {
		serde_json::json!({
			"mint_url": "https://mint.example.com", "direction": "Outgoing",
			"amount": 10, "fee": 1, "unit": "sat", "ys": [], "timestamp": 42,
			"memo": null, "metadata": {}, "quote_id": "quote-1",
			"payment_request": "invoice", "payment_proof": "preimage",
			"payment_method": "bolt11", "saga_id": "019fa338-b72f-7f21-9bb2-a504cdd5927b"
		})
	}

	#[test]
	fn transaction_status_is_preserved_in_orange_payments() {
		for (status, expected) in [
			(cdk::wallet::types::TransactionStatus::Pending, crate::store::TxStatus::Pending),
			(cdk::wallet::types::TransactionStatus::Completed, crate::store::TxStatus::Completed),
			(cdk::wallet::types::TransactionStatus::Failed, crate::store::TxStatus::Failed),
		] {
			let mut tx: Transaction = serde_json::from_value(legacy_transaction()).unwrap();
			tx.status = status;
			let payment =
				super::super::Cashu::convert_transaction_to_payment(tx, &CurrencyUnit::Sat)
					.unwrap();
			assert_eq!(payment.status, expected);
		}
	}

	#[test]
	fn outgoing_retries_surface_one_payment_in_either_storage_order() {
		use super::super::Cashu;
		use cdk::wallet::types::TransactionStatus::{Completed, Failed, Pending};
		for (old_status, new_status, settled_wins) in [
			(Failed, Pending, false),
			(Failed, Completed, false),
			(Completed, Failed, true),
			(Pending, Failed, false),
		] {
			for same_second in [false, true] {
				let mut old: Transaction = serde_json::from_value(legacy_transaction()).unwrap();
				old.status = old_status;
				old.saga_id = Some("019fa338-b72f-7000-8000-000000000001".parse().unwrap());
				let mut retry = old.clone();
				retry.status = new_status;
				retry.saga_id = Some("019fa338-b730-7000-8000-000000000001".parse().unwrap());
				retry.timestamp += u64::from(!same_second);
				retry.fee = Amount::from(2);
				let expected = if settled_wins { &old } else { &retry };
				let expected =
					Cashu::convert_transaction_to_payment(expected.clone(), &CurrencyUnit::Sat)
						.unwrap();
				for attempts in [vec![old.clone(), retry.clone()], vec![retry.clone(), old.clone()]]
				{
					let payments =
						Cashu::convert_transactions_to_payments(attempts, &CurrencyUnit::Sat)
							.unwrap();
					assert_eq!(payments.len(), 1);
					assert_eq!(payments[0].id, expected.id);
					assert_eq!(payments[0].status, expected.status);
					assert_eq!(payments[0].fee, expected.fee);
					assert_eq!(payments[0].time_since_epoch, expected.time_since_epoch);
				}
			}
		}
	}

	#[test]
	fn reconciliation_keeps_distinct_quotes_and_repeated_incoming_receipts() {
		use super::super::Cashu;
		let outgoing: Transaction = serde_json::from_value(legacy_transaction()).unwrap();
		let mut another_quote = outgoing.clone();
		another_quote.quote_id = Some("quote-2".into());
		let mut incoming = outgoing.clone();
		incoming.direction = cdk::wallet::types::TransactionDirection::Incoming;
		let mut second_receipt = incoming.clone();
		second_receipt.saga_id = Some(uuid::Uuid::from_u128(2));
		second_receipt.amount = Amount::from(20);
		let payments = Cashu::convert_transactions_to_payments(
			vec![outgoing, another_quote, incoming, second_receipt],
			&CurrencyUnit::Sat,
		)
		.unwrap();
		assert_eq!(payments.len(), 4);
		assert_ne!(payments[0].id, payments[1].id);
		assert!(!payments[2].outbound && !payments[3].outbound);
		assert_ne!(payments[2].amount, payments[3].amount);
	}

	#[tokio::test]
	async fn transaction_migration_preserves_conflicting_records() {
		let (path, store) = migration_store();
		let data = serde_json::to_vec(&legacy_transaction()).unwrap();
		let mut tx: Transaction = serde_json::from_slice(&data).unwrap();
		let old_key = TransactionId::new(tx.ys.clone()).to_string();
		KVStore::write(store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &old_key, data.clone())
			.await
			.unwrap();
		tx.amount = Amount::from(99);
		let conflicting = serde_json::to_vec(&tx).unwrap();
		KVStore::write(
			store.as_ref(),
			CASHU_PRIMARY_KEY,
			TRANSACTIONS_KEY,
			&tx.id().to_string(),
			conflicting.clone(),
		)
		.await
		.unwrap();
		assert!(matches!(CashuKvDatabase::new(store.clone()).await, Err(DatabaseError::Duplicate)));
		assert_eq!(
			KVStore::read(store.as_ref(), CASHU_PRIMARY_KEY, TRANSACTIONS_KEY, &old_key)
				.await
				.unwrap(),
			data
		);
		assert_eq!(
			KVStore::read(
				store.as_ref(),
				CASHU_PRIMARY_KEY,
				TRANSACTIONS_KEY,
				&tx.id().to_string()
			)
			.await
			.unwrap(),
			conflicting
		);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test]
	async fn derivation_counters_are_namespaced_persistent_and_checked() {
		let (path, store) = migration_store();
		let db = Arc::new(CashuKvDatabase::new(store.clone()).await.unwrap());
		let (a, b) = tokio::join!(
			db.increment_derivation_counter("nut20_quote", 1),
			db.increment_derivation_counter("nut20_quote", 1)
		);
		let mut counts = [a.unwrap(), b.unwrap()];
		counts.sort();
		assert_eq!(counts, [1, 2]);
		assert_eq!(db.increment_derivation_counter("other", 0).await.unwrap(), 0);
		drop(db);
		let db = CashuKvDatabase::new(store.clone()).await.unwrap();
		assert_eq!(db.increment_derivation_counter("nut20_quote", 0).await.unwrap(), 2);
		assert!(db.increment_derivation_counter("nut20_quote", u32::MAX).await.is_err());
		assert_eq!(db.increment_derivation_counter("nut20_quote", 0).await.unwrap(), 2);
		drop(db);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test]
	async fn release_proofs_preserves_spent_and_foreign_ownership_after_restart() {
		let (path, store) = migration_store();
		let db = CashuKvDatabase::new(store.clone()).await.unwrap();
		let operation = uuid::Uuid::from_u128(1);
		let other = uuid::Uuid::from_u128(2);
		let reserved = proof_info("reserved", 1);
		let mut pending = proof_info("pending", 2);
		pending.state = State::Pending;
		pending.used_by_operation = Some(operation);
		let mut spent = proof_info("spent", 4);
		spent.state = State::Spent;
		spent.used_by_operation = Some(operation);
		let mut foreign = proof_info("foreign", 8);
		foreign.state = State::Reserved;
		foreign.used_by_operation = Some(other);
		let mut legacy = proof_info("legacy reservation", 16);
		legacy.state = State::Reserved;
		db.update_proofs(
			vec![reserved.clone(), pending.clone(), spent.clone(), foreign.clone(), legacy.clone()],
			vec![],
		)
		.await
		.unwrap();
		db.reserve_proofs(vec![reserved.y], &operation).await.unwrap();
		// A stale legacy index must not release spent or reassigned proofs.
		let index: Vec<_> = [legacy.y, spent.y, foreign.y]
			.into_iter()
			.map(|y| hex::encode(y.serialize()))
			.collect();
		KVStore::write(
			store.as_ref(),
			CASHU_PRIMARY_KEY,
			PROOF_RESERVATIONS_KEY,
			&operation.to_string(),
			serde_json::to_vec(&index).unwrap(),
		)
		.await
		.unwrap();
		drop(db);
		let db = CashuKvDatabase::new(store.clone()).await.unwrap();
		db.release_proofs(&operation).await.unwrap();
		let proofs = all_proofs(&db).await;
		for y in [reserved.y, pending.y, legacy.y] {
			let proof = proofs.iter().find(|p| p.y == y).unwrap();
			assert_eq!(proof.state, State::Unspent);
			assert_eq!(proof.used_by_operation, None);
		}
		assert!(proofs.contains(&spent));
		assert!(proofs.contains(&foreign));
		drop(db);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[test]
	fn update_proofs_cache_replaces_existing_proof_with_same_y() {
		let original = proof_info("same cached proof", 1);
		let replacement = proof_info("same cached proof", 2);
		let mut cache = vec![original.clone()];

		CashuKvDatabase::update_proofs_cache(&mut cache, vec![replacement.clone()], vec![]);

		assert_eq!(cache, vec![replacement]);
		assert_eq!(cache.iter().filter(|proof| proof.y == original.y).count(), 1);
	}

	#[test]
	fn update_proofs_cache_deduplicates_added_proofs_by_y() {
		let original = proof_info("duplicate added proof", 1);
		let replacement = proof_info("duplicate added proof", 2);
		let mut cache = Vec::new();
		CashuKvDatabase::update_proofs_cache(
			&mut cache,
			vec![original.clone(), replacement.clone()],
			vec![],
		);
		assert_eq!(cache, vec![replacement]);
		assert_eq!(cache.iter().filter(|proof| proof.y == original.y).count(), 1);
	}

	#[tokio::test]
	async fn committed_proof_reads_do_not_wait_for_the_mutation_lock() {
		let store = Arc::new(ProofTestStore::default());
		let database = CashuKvDatabase::new(store).await.unwrap();
		let proof = proof_info("committed proof", 2);
		database.update_proofs(vec![proof.clone()], vec![]).await.unwrap();
		let _writer = database.proofs_mutation_lock.lock().await;
		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			assert_eq!(
				database.get_proofs_by_ys(vec![proof.y]).await.unwrap(),
				vec![proof.clone()]
			);
			assert_eq!(all_proofs(&database).await, vec![proof]);
			assert_eq!(database.get_balance(None, None, None).await.unwrap(), 2);
		})
		.await
		.expect("committed reads should not wait for a writer");
	}

	#[test]
	fn update_proofs_cache_removal_wins_over_added_proof() {
		let proof = proof_info("removed cached proof", 1);
		let mut cache = vec![proof.clone()];

		CashuKvDatabase::update_proofs_cache(&mut cache, vec![proof.clone()], vec![proof.y]);

		assert!(cache.is_empty());
	}

	#[tokio::test]
	async fn concurrent_proof_updates_do_not_lose_changes() {
		let store = Arc::new(ProofTestStore::default());
		let database = Arc::new(CashuKvDatabase::new(store.clone()).await.unwrap());
		let expected: Vec<_> = (0..40)
			.map(|index| proof_info(&format!("concurrent proof {index}"), index + 1))
			.collect();

		let mut tasks = Vec::with_capacity(expected.len());
		for proof in expected.clone() {
			let database = Arc::clone(&database);
			tasks.push(tokio::spawn(async move {
				database.update_proofs(vec![proof], vec![]).await.unwrap();
			}));
		}
		for task in tasks {
			task.await.unwrap();
		}

		let committed = all_proofs(&database).await;
		assert_eq!(committed.len(), expected.len());
		assert!(expected.iter().all(|proof| committed.contains(proof)));

		let restarted = CashuKvDatabase::new(store).await.unwrap();
		let reloaded = all_proofs(&restarted).await;
		assert_eq!(reloaded.len(), expected.len());
		assert!(expected.iter().all(|proof| reloaded.contains(proof)));
	}

	#[tokio::test]
	async fn proof_state_updates_persist_the_committed_snapshot() {
		let store = Arc::new(ProofTestStore::default());
		let database = CashuKvDatabase::new(store.clone()).await.unwrap();
		let updated = proof_info("state updated proof", 1);
		let unchanged = proof_info("state unchanged proof", 2);
		database.update_proofs(vec![updated.clone(), unchanged.clone()], vec![]).await.unwrap();

		database.update_proofs_state(vec![updated.y], State::Reserved).await.unwrap();

		let proofs = all_proofs(&database).await;
		assert_eq!(
			proofs.iter().find(|proof| proof.y == updated.y).unwrap().state,
			State::Reserved
		);
		assert_eq!(
			proofs.iter().find(|proof| proof.y == unchanged.y).unwrap().state,
			State::Unspent
		);
		let restarted = CashuKvDatabase::new(store).await.unwrap();
		assert_eq!(all_proofs(&restarted).await, proofs);
	}

	#[tokio::test]
	async fn failed_persistence_leaves_committed_cache_unchanged() {
		let store = Arc::new(ProofTestStore::default());
		let database = CashuKvDatabase::new(store.clone()).await.unwrap();
		let committed = proof_info("committed proof", 1);
		let rejected = proof_info("rejected proof", 2);
		database.update_proofs(vec![committed.clone()], vec![]).await.unwrap();
		store.fail_next_proof_write();

		let result = database.update_proofs(vec![rejected], vec![committed.y]).await;

		assert!(result.is_err());
		assert_eq!(all_proofs(&database).await, vec![committed.clone()]);

		store.fail_next_proof_write();
		let result = database.update_proofs_state(vec![committed.y], State::Reserved).await;
		assert!(result.is_err());
		assert_eq!(all_proofs(&database).await, vec![committed.clone()]);

		let restarted = CashuKvDatabase::new(store).await.unwrap();
		assert_eq!(all_proofs(&restarted).await, vec![committed]);
	}

	#[tokio::test]
	async fn empty_proof_blob_is_treated_as_missing() {
		let store = Arc::new(ProofTestStore::default());
		store.set_raw_proof_blob(Vec::new());

		let database = CashuKvDatabase::new(store).await.unwrap();

		assert!(all_proofs(&database).await.is_empty());
	}

	#[tokio::test]
	async fn duplicate_added_proof_y_uses_the_last_proof() {
		let store = Arc::new(ProofTestStore::default());
		let database = CashuKvDatabase::new(store.clone()).await.unwrap();
		let original = proof_info("duplicate persisted proof", 1);
		let replacement = proof_info("duplicate persisted proof", 2);

		database.update_proofs(vec![original, replacement.clone()], vec![]).await.unwrap();

		assert_eq!(all_proofs(&database).await, vec![replacement.clone()]);
		let restarted = CashuKvDatabase::new(store).await.unwrap();
		assert_eq!(all_proofs(&restarted).await, vec![replacement]);
	}

	#[tokio::test]
	async fn duplicate_proof_y_in_stored_blob_is_rejected() {
		let store = Arc::new(ProofTestStore::default());
		let original = proof_info("invalid duplicate proof", 1);
		let duplicate = proof_info("invalid duplicate proof", 2);
		store.set_proof_blob(&ProofsBlob {
			schema_version: PROOFS_SCHEMA_VERSION,
			proofs: vec![original, duplicate],
		});

		let result = CashuKvDatabase::new(store).await;

		assert!(matches!(result, Err(DatabaseError::Duplicate)));
	}

	#[tokio::test]
	async fn unsupported_proof_blob_schema_is_rejected() {
		let store = Arc::new(ProofTestStore::default());
		store.set_proof_blob(&ProofsBlob { schema_version: 2, proofs: vec![] });

		let result = CashuKvDatabase::new(store).await;

		assert!(matches!(result, Err(DatabaseError::InvalidFormat)));
	}

	#[test]
	fn realistic_large_proof_set_blob_size() {
		const PROOF_COUNT: usize = 1_500;
		let proofs: Vec<_> = (0..PROOF_COUNT)
			.map(|index| {
				let secret = format!("{index:064x}");
				proof_info(&secret, 1 << (index % 16))
			})
			.collect();
		let serialized =
			serde_json::to_vec(&ProofsBlob { schema_version: PROOFS_SCHEMA_VERSION, proofs })
				.unwrap();

		eprintln!(
			"serialized {PROOF_COUNT}-proof snapshot: {} bytes ({:.1} bytes/proof)",
			serialized.len(),
			serialized.len() as f64 / PROOF_COUNT as f64
		);
		assert!(serialized.len() < 1024 * 1024);
	}
}

#[cfg(test)]
#[path = "cashu_store_upgrade_tests.rs"]
mod upgrade_tests;
