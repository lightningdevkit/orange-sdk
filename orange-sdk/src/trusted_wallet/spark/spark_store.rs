//! Spark KV store implementation

use std::collections::HashMap;
use std::sync::Arc;

use crate::io;

use crate::dyn_store::DynStore;
use breez_sdk_spark::sync_storage::{
	IncomingChange, OutgoingChange, Record, RecordChange, RecordId, UnversionedRecordChange,
};
use breez_sdk_spark::{
	AssetFilter, Contact, ConversionFilter, ConversionInfo, ConversionStatus, DepositInfo,
	ListContactsRequest, Payment, PaymentDetails, PaymentMetadata, PaymentMethod,
	SetLnurlMetadataItem, StorageError, StorageListPaymentsRequest, StoragePaymentDetailsFilter,
	StoredCrossChainSwap, UpdateDepositPayload,
};
use ldk_node::bitcoin::hashes::Hash;
use ldk_node::bitcoin::hashes::sha256::Hash as Sha256;
use ldk_node::bitcoin::hex::DisplayHex;
use ldk_node::lightning::util::persist::KVSTORE_NAMESPACE_KEY_MAX_LEN;
use ldk_node::lightning::util::persist::KVStore;
use tokio::sync::Mutex;

const SPARK_PRIMARY_NAMESPACE: &str = "spark";
const SPARK_CACHE_NAMESPACE: &str = "cache";
const SPARK_PAYMENTS_NAMESPACE: &str = "payment";
const SPARK_DEPOSITS_NAMESPACE: &str = "deposit";
const SPARK_CROSS_CHAIN_NAMESPACE: &str = "cross_chain";
const SPARK_METADATA_NAMESPACE: &str = "metadata";
const SPARK_SYNC_STATE_NAMESPACE: &str = "sync_state";
const SPARK_SYNC_OUT_NAMESPACE: &str = "sync_out";
const SPARK_SYNC_IN_NAMESPACE: &str = "sync_in";
const SPARK_SYNC_REV_NAMESPACE: &str = "sync_rev";

/// Key used to store the last server-acknowledged revision.
const REVISION_KEY: &str = "revision";
/// Key used to store the local outgoing queue counter.
const LOCAL_REVISION_KEY: &str = "local_revision";

#[derive(Clone)]
pub(crate) struct SparkStore {
	pub(crate) store: Arc<dyn DynStore>,
	local_revision_lock: Arc<Mutex<()>>,
	payment_update_lock: Arc<Mutex<()>>,
	deposit_update_lock: Arc<Mutex<()>>,
}

/// The Spark sdk can produce keys that are too long, we just truncate them here
fn sanitize_key(key: String) -> String {
	if key.len() > KVSTORE_NAMESPACE_KEY_MAX_LEN {
		key[..KVSTORE_NAMESPACE_KEY_MAX_LEN].to_string()
	} else {
		key
	}
}

fn sync_record_key(parts: &[&str]) -> String {
	let key = parts.iter().fold(String::new(), |mut key, part| {
		key.push_str(&part.len().to_string());
		key.push('_');
		key.push_str(part);
		key
	});

	if key.len() > KVSTORE_NAMESPACE_KEY_MAX_LEN {
		format!("h_{}", Sha256::hash(key.as_bytes()).to_byte_array().as_hex())
	} else {
		key
	}
}

/// Create a KV key from a RecordId.
fn record_id_key(id: &RecordId) -> String {
	sync_record_key(&[&id.r#type, &id.data_id])
}

fn incoming_record_key(record: &Record) -> String {
	sync_record_key(&[&record.id.r#type, &record.id.data_id, &record.revision.to_string()])
}

/// Serialize a Record to JSON bytes.
fn record_to_bytes(record: &Record) -> Result<Vec<u8>, StorageError> {
	let obj = serde_json::json!({
		"record_type": record.id.r#type,
		"data_id": record.id.data_id,
		"schema_version": record.schema_version,
		"data": record.data,
		"revision": record.revision,
	});
	serde_json::to_vec(&obj).map_err(|e| StorageError::Serialization(format!("{e:?}")))
}

/// Deserialize a Record from JSON bytes.
fn bytes_to_record(bytes: &[u8]) -> Result<Record, StorageError> {
	let v: serde_json::Value =
		serde_json::from_slice(bytes).map_err(|e| StorageError::Serialization(format!("{e:?}")))?;
	Ok(Record {
		id: RecordId::new(
			v["record_type"].as_str().unwrap_or_default().to_string(),
			v["data_id"].as_str().unwrap_or_default().to_string(),
		),
		schema_version: v["schema_version"].as_str().unwrap_or_default().to_string(),
		data: serde_json::from_value(v["data"].clone())
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?,
		revision: v["revision"].as_u64().unwrap_or(0),
	})
}

impl SparkStore {
	pub(crate) fn new(store: Arc<dyn DynStore>) -> Self {
		Self {
			store,
			local_revision_lock: Arc::new(Mutex::new(())),
			payment_update_lock: Arc::new(Mutex::new(())),
			deposit_update_lock: Arc::new(Mutex::new(())),
		}
	}

	/// Run before starting the SDK, which otherwise cannot read old deposit payments.
	pub(crate) async fn migrate_deposit_details(&self) -> Result<(), StorageError> {
		use breez_sdk_spark::Storage;
		const MIGRATION_KEY: &str = "deposit_vout_migrated";
		if self.get_cached_item(MIGRATION_KEY.to_string()).await?.is_some() {
			return Ok(());
		}
		let keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_PAYMENTS_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		let mut sync_reset = false;
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_PAYMENTS_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
			let mut payment: serde_json::Value = serde_json::from_slice(&data)?;
			let legacy_deposit = payment["details"]["Deposit"]
				.as_object()
				.is_some_and(|details| !details.contains_key("vout"));
			if !legacy_deposit {
				continue;
			}
			// Reset before changing any records so an interrupted migration still resyncs.
			if !sync_reset {
				if let Some(value) = self.get_cached_item("sync_offset".to_string()).await? {
					let mut sync: serde_json::Value = serde_json::from_str(&value)?;
					let object = sync.as_object_mut().ok_or_else(|| {
						StorageError::Serialization("sync_offset must be an object".to_string())
					})?;
					object.insert("offset".to_string(), serde_json::json!(0));
					self.set_cached_item("sync_offset".to_string(), serde_json::to_string(&sync)?)
						.await?;
				}
				sync_reset = true;
			}
			// The original output index is unknown. Match the upstream migration by
			// retaining the payment and letting sync recover its deposit details.
			payment["details"] = serde_json::Value::Null;
			KVStore::write(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_PAYMENTS_NAMESPACE,
				&key,
				serde_json::to_vec(&payment)?,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		}
		self.set_cached_item(MIGRATION_KEY.to_string(), "true".to_string()).await
	}

	/// Read the sync state for a given RecordId, if it exists.
	async fn read_sync_state(&self, id: &RecordId) -> Result<Option<Record>, StorageError> {
		let key = record_id_key(id);
		match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_STATE_NAMESPACE,
			&key,
		)
		.await
		{
			Ok(bytes) => Ok(Some(bytes_to_record(&bytes)?)),
			Err(e) => {
				if let io::ErrorKind::NotFound = e.kind() {
					Ok(None)
				} else {
					Err(StorageError::Implementation(format!("{e:?}")))
				}
			},
		}
	}

	/// Write/update the sync state for a record.
	async fn write_sync_state(&self, record: &Record) -> Result<(), StorageError> {
		let key = record_id_key(&record.id);
		let data = record_to_bytes(record)?;
		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_STATE_NAMESPACE,
			&key,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	/// Read a u64 value from the sync_rev namespace.
	async fn read_revision(&self, key: &str) -> Result<u64, StorageError> {
		match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_REV_NAMESPACE,
			key,
		)
		.await
		{
			Ok(bytes) => {
				let s = String::from_utf8(bytes)
					.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;
				Ok(s.parse::<u64>().unwrap_or(0))
			},
			Err(e) => {
				if let io::ErrorKind::NotFound = e.kind() {
					Ok(0)
				} else {
					Err(StorageError::Implementation(format!("{e:?}")))
				}
			},
		}
	}

	/// Write a u64 value to the sync_rev namespace.
	async fn write_revision(&self, key: &str, value: u64) -> Result<(), StorageError> {
		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_REV_NAMESPACE,
			key,
			value.to_string().into_bytes(),
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	/// Update the server revision to the max of current and new.
	async fn update_server_revision(&self, new_revision: u64) -> Result<(), StorageError> {
		let current = self.read_revision(REVISION_KEY).await?;
		if new_revision > current {
			self.write_revision(REVISION_KEY, new_revision).await?;
		}
		Ok(())
	}

	/// Allocate the next local outgoing revision counter.
	async fn next_local_revision(&self) -> Result<u64, StorageError> {
		let _guard = self.local_revision_lock.lock().await;
		let current = self.read_revision(LOCAL_REVISION_KEY).await?;
		let next = current + 1;
		self.write_revision(LOCAL_REVISION_KEY, next).await?;
		Ok(next)
	}
}

#[async_trait::async_trait]
impl breez_sdk_spark::Storage for SparkStore {
	async fn delete_cached_item(&self, key: String) -> Result<(), StorageError> {
		let key = sanitize_key(key);
		KVStore::remove(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CACHE_NAMESPACE,
			&key,
			false,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	async fn get_cached_item(&self, key: String) -> Result<Option<String>, StorageError> {
		let key = sanitize_key(key);
		match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CACHE_NAMESPACE,
			&key,
		)
		.await
		{
			Ok(bytes) => Ok(Some(String::from_utf8(bytes).map_err(|e| {
				StorageError::Serialization(format!("Invalid UTF-8 in cached item: {e:?}"))
			})?)),
			Err(e) => {
				if let io::ErrorKind::NotFound = e.kind() {
					Ok(None)
				} else {
					Err(StorageError::Implementation(format!("{e:?}")))
				}
			},
		}
	}

	async fn set_cached_item(&self, key: String, value: String) -> Result<(), StorageError> {
		let key = sanitize_key(key);
		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CACHE_NAMESPACE,
			&key,
			value.into_bytes(),
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	async fn list_payments(
		&self, request: StorageListPaymentsRequest,
	) -> Result<Vec<breez_sdk_spark::Payment>, StorageError> {
		let keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_PAYMENTS_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		let metadata_keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_METADATA_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		let mut metadata_by_payment: HashMap<String, PaymentMetadata> =
			HashMap::with_capacity(metadata_keys.len());
		for key in metadata_keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_METADATA_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
			if let Ok(meta) = serde_json::from_slice::<PaymentMetadata>(&data) {
				metadata_by_payment.insert(key, meta);
			}
		}

		let mut payments = Vec::with_capacity(keys.len());
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_PAYMENTS_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

			let payment: breez_sdk_spark::Payment = serde_json::from_slice(&data)
				.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

			let metadata = metadata_by_payment.get(&payment.id);
			if !matches_list_payments_request(&payment, metadata, &request) {
				continue;
			}

			payments.push(payment);
		}

		let sort_ascending = request.sort_ascending.unwrap_or(false);
		if sort_ascending {
			payments.sort_by_key(|p| p.timestamp);
		} else {
			payments.sort_by_key(|p| std::cmp::Reverse(p.timestamp));
		}

		// apply offset and limit
		let start = request.offset.unwrap_or(0) as usize;
		let end = if let Some(l) = request.limit {
			start.saturating_add(l as usize).min(payments.len())
		} else {
			payments.len()
		};
		let payments =
			if start < payments.len() { payments[start..end].to_vec() } else { Vec::new() };

		Ok(payments)
	}

	async fn apply_payment_update(&self, payment: Payment) -> Result<bool, StorageError> {
		// Keep the status check and write atomic across SDK tasks sharing this store.
		let _guard = self.payment_update_lock.lock().await;
		let stored_status = match self.get_payment_by_id(payment.id.clone()).await {
			Ok(stored) => Some(stored.status),
			Err(StorageError::NotFound) => None,
			Err(e) => return Err(e),
		};
		if let Some(status) = stored_status {
			if status.is_final() && status != payment.status {
				return Ok(false);
			}
		}
		let should_emit = stored_status != Some(payment.status);
		let data = serde_json::to_vec(&payment)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_PAYMENTS_NAMESPACE,
			&payment.id,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(should_emit)
	}

	async fn insert_payment_metadata(
		&self, payment_id: String, metadata: PaymentMetadata,
	) -> Result<(), StorageError> {
		// Read existing metadata to merge (COALESCE behavior)
		let existing = match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_METADATA_NAMESPACE,
			&payment_id,
		)
		.await
		{
			Ok(bytes) => serde_json::from_slice::<PaymentMetadata>(&bytes).ok(),
			Err(_) => None,
		};

		let merged = if let Some(existing) = existing {
			PaymentMetadata {
				parent_payment_id: metadata.parent_payment_id.or(existing.parent_payment_id),
				lnurl_pay_info: metadata.lnurl_pay_info.or(existing.lnurl_pay_info),
				lnurl_withdraw_info: metadata.lnurl_withdraw_info.or(existing.lnurl_withdraw_info),
				lnurl_description: metadata.lnurl_description.or(existing.lnurl_description),
				conversion_info: metadata.conversion_info.or(existing.conversion_info),
				conversion_status: metadata.conversion_status.or(existing.conversion_status),
			}
		} else {
			metadata
		};

		let data = serde_json::to_vec(&merged)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_METADATA_NAMESPACE,
			&payment_id,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	async fn get_payment_by_id(
		&self, id: String,
	) -> Result<breez_sdk_spark::Payment, StorageError> {
		let data = KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_PAYMENTS_NAMESPACE,
			&id,
		)
		.await
		.map_err(|e| match e.kind() {
			io::ErrorKind::NotFound => StorageError::NotFound,
			_ => StorageError::Implementation(format!("{e:?}")),
		})?;

		let payment: breez_sdk_spark::Payment = serde_json::from_slice(&data)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;
		Ok(payment)
	}

	async fn get_payment_by_invoice(
		&self, invoice: String,
	) -> Result<Option<Payment>, StorageError> {
		let payments = self.list_payments(StorageListPaymentsRequest::default()).await?;

		let p = payments.into_iter().find(|p| {
			if let Some(details) = p.details.as_ref() {
				match details {
					PaymentDetails::Spark { invoice_details, .. } => {
						if invoice_details.as_ref().is_some_and(|i| i.invoice == invoice) {
							return true;
						}
					},
					PaymentDetails::Token { .. } => {},
					PaymentDetails::Lightning { invoice: inv, .. } => {
						if *inv == invoice {
							return true;
						}
					},
					PaymentDetails::Withdraw { .. } => {},
					PaymentDetails::Deposit { .. } => {},
				}
			}
			false
		});

		Ok(p)
	}

	async fn get_payments_by_parent_ids(
		&self, parent_payment_ids: Vec<String>,
	) -> Result<HashMap<String, Vec<Payment>>, StorageError> {
		if parent_payment_ids.is_empty() {
			return Ok(HashMap::new());
		}

		let keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_METADATA_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		let parent_set: std::collections::HashSet<&str> =
			parent_payment_ids.iter().map(|s| s.as_str()).collect();
		let mut result: HashMap<String, Vec<Payment>> = HashMap::new();

		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_METADATA_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

			if let Ok(metadata) = serde_json::from_slice::<PaymentMetadata>(&data) {
				if let Some(ref parent_id) = metadata.parent_payment_id {
					if parent_set.contains(parent_id.as_str()) {
						// key is the payment_id
						if let Ok(payment) = self.get_payment_by_id(key).await {
							result.entry(parent_id.clone()).or_default().push(payment);
						}
					}
				}
			}
		}

		// Sort by timestamp within each group
		for payments in result.values_mut() {
			payments.sort_by_key(|p| p.timestamp);
		}

		Ok(result)
	}

	async fn add_deposit(
		&self, txid: String, vout: u32, amount_sats: u64, is_mature: bool,
	) -> Result<(), StorageError> {
		let _guard = self.deposit_update_lock.lock().await;
		let id = format!("{txid}_{vout}");
		let mut info = match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			&id,
		)
		.await
		{
			Ok(data) => serde_json::from_slice(&data)?,
			Err(e) if e.kind() == io::ErrorKind::NotFound => DepositInfo {
				txid,
				vout,
				amount_sats,
				is_mature,
				refund_tx: None,
				refund_tx_id: None,
				claim_error: None,
				refund_state: None,
				instant_claim_status: None,
			},
			Err(e) => return Err(StorageError::Implementation(format!("{e:?}"))),
		};
		info.amount_sats = amount_sats;
		info.is_mature = is_mature;

		let data =
			serde_json::to_vec(&info).map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			&id,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		Ok(())
	}

	async fn delete_deposit(&self, txid: String, vout: u32) -> Result<(), StorageError> {
		let _guard = self.deposit_update_lock.lock().await;
		let id = format!("{txid}_{vout}");
		KVStore::remove(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			&id,
			false,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		Ok(())
	}

	async fn list_deposits(&self) -> Result<Vec<DepositInfo>, StorageError> {
		let keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_DEPOSITS_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		let mut deposits = Vec::with_capacity(keys.len());
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_DEPOSITS_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

			let deposit: DepositInfo = serde_json::from_slice(&data)
				.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;
			deposits.push(deposit);
		}

		Ok(deposits)
	}

	async fn update_deposit(
		&self, txid: String, vout: u32, payload: UpdateDepositPayload,
	) -> Result<(), StorageError> {
		let _guard = self.deposit_update_lock.lock().await;
		let id = format!("{txid}_{vout}");

		let data = match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			&id,
		)
		.await
		{
			Ok(data) => data,
			Err(e) => {
				if let io::ErrorKind::NotFound = e.kind() {
					// deposit does not exist, nothing to update
					return Ok(());
				} else {
					Err(StorageError::Implementation(format!("{e:?}")))?
				}
			},
		};

		let mut deposit: DepositInfo = serde_json::from_slice(&data)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		match payload {
			UpdateDepositPayload::ClaimError { error } => {
				deposit.claim_error = Some(error);
			},
			UpdateDepositPayload::Refund { refund_txid, refund_tx, state } => {
				deposit.refund_tx_id = Some(refund_txid);
				deposit.refund_tx = Some(refund_tx);
				deposit.refund_state = Some(state);
				deposit.claim_error = None;
			},
			UpdateDepositPayload::InstantClaim { status } => {
				deposit.instant_claim_status = Some(status);
			},
			UpdateDepositPayload::RefundBroadcastState { refund_txid, state } => {
				if deposit.refund_tx_id.as_ref() != Some(&refund_txid) {
					return Ok(());
				}
				deposit.refund_state = Some(state);
			},
		}

		let data = serde_json::to_vec(&deposit)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			&id,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		Ok(())
	}

	async fn set_cross_chain_swap(&self, swap: StoredCrossChainSwap) -> Result<(), StorageError> {
		let key = sync_record_key(&[&swap.provider, &swap.id]);
		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CROSS_CHAIN_NAMESPACE,
			&key,
			serde_json::to_vec(&swap)?,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))
	}

	async fn get_cross_chain_swap(
		&self, provider: String, id: String,
	) -> Result<Option<StoredCrossChainSwap>, StorageError> {
		let key = sync_record_key(&[&provider, &id]);
		match KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CROSS_CHAIN_NAMESPACE,
			&key,
		)
		.await
		{
			Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(StorageError::Implementation(format!("{e:?}"))),
		}
	}

	async fn list_active_cross_chain_swaps(
		&self, provider: String,
	) -> Result<Vec<StoredCrossChainSwap>, StorageError> {
		let keys = KVStore::list(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_CROSS_CHAIN_NAMESPACE,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		let mut swaps = Vec::new();
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_CROSS_CHAIN_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
			let swap: StoredCrossChainSwap = serde_json::from_slice(&data)?;
			if swap.provider == provider && !swap.is_terminal {
				swaps.push(swap);
			}
		}
		Ok(swaps)
	}

	async fn set_lnurl_metadata(
		&self, _metadata: Vec<SetLnurlMetadataItem>,
	) -> Result<(), StorageError> {
		// we don't use this
		Ok(())
	}

	async fn list_contacts(
		&self, _request: ListContactsRequest,
	) -> Result<Vec<Contact>, StorageError> {
		// Contacts are not used by orange-sdk
		Ok(Vec::new())
	}

	async fn get_contact(&self, _id: String) -> Result<Contact, StorageError> {
		// Contacts are not used by orange-sdk
		Err(StorageError::Implementation("contacts are not supported".to_string()))
	}

	async fn insert_contact(&self, _contact: Contact) -> Result<(), StorageError> {
		// Contacts are not used by orange-sdk
		Ok(())
	}

	async fn delete_contact(&self, _id: String) -> Result<(), StorageError> {
		// Contacts are not used by orange-sdk
		Ok(())
	}

	async fn add_outgoing_change(
		&self, record: UnversionedRecordChange,
	) -> Result<u64, StorageError> {
		let local_revision = self.next_local_revision().await?;

		let entry = serde_json::json!({
			"record_type": record.id.r#type,
			"data_id": record.id.data_id,
			"schema_version": record.schema_version,
			"updated_fields": record.updated_fields,
			"local_revision": local_revision,
		});

		let data = serde_json::to_vec(&entry)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;
		// Zero-pad for correct lexicographic ordering
		let key = format!("{local_revision:020}");

		KVStore::write(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_OUT_NAMESPACE,
			&key,
			data,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		Ok(local_revision)
	}

	async fn complete_outgoing_sync(
		&self, record: Record, local_revision: u64,
	) -> Result<(), StorageError> {
		// Remove the pending outgoing record
		let key = format!("{local_revision:020}");
		let _ = KVStore::remove(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_OUT_NAMESPACE,
			&key,
			false,
		)
		.await;

		// Update sync state with the server-acknowledged record
		self.write_sync_state(&record).await?;

		// Update the committed server revision
		self.update_server_revision(record.revision).await?;

		Ok(())
	}

	async fn get_pending_outgoing_changes(
		&self, limit: u32,
	) -> Result<Vec<OutgoingChange>, StorageError> {
		let mut keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_SYNC_OUT_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		// Sort ascending by local_revision (zero-padded keys sort correctly)
		keys.sort();
		keys.truncate(limit as usize);

		let mut results = Vec::new();
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_SYNC_OUT_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

			let v: serde_json::Value = serde_json::from_slice(&data)
				.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

			let record_type = v["record_type"].as_str().unwrap_or_default().to_string();
			let data_id = v["data_id"].as_str().unwrap_or_default().to_string();

			let change = RecordChange {
				id: RecordId::new(record_type.clone(), data_id.clone()),
				schema_version: v["schema_version"].as_str().unwrap_or_default().to_string(),
				updated_fields: serde_json::from_value(v["updated_fields"].clone())
					.map_err(|e| StorageError::Serialization(format!("{e:?}")))?,
				local_revision: v["local_revision"].as_u64().unwrap_or(0),
			};

			// Get parent state from sync_state if it exists
			let parent = self.read_sync_state(&RecordId::new(record_type, data_id)).await?;

			results.push(OutgoingChange { change, parent });
		}

		Ok(results)
	}

	async fn get_last_revision(&self) -> Result<u64, StorageError> {
		self.read_revision(REVISION_KEY).await
	}

	async fn insert_incoming_records(&self, records: Vec<Record>) -> Result<(), StorageError> {
		for record in records {
			let key = incoming_record_key(&record);
			let data = record_to_bytes(&record)?;

			KVStore::write(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_SYNC_IN_NAMESPACE,
				&key,
				data,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;
		}
		Ok(())
	}

	async fn delete_incoming_record(&self, record: Record) -> Result<(), StorageError> {
		let key = incoming_record_key(&record);
		let _ = KVStore::remove(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_IN_NAMESPACE,
			&key,
			false,
		)
		.await;
		Ok(())
	}

	async fn get_incoming_records(&self, limit: u32) -> Result<Vec<IncomingChange>, StorageError> {
		let keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_SYNC_IN_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		// Read all incoming records
		let mut incoming: Vec<Record> = Vec::new();
		for key in keys {
			let data = KVStore::read(
				self.store.as_ref(),
				SPARK_PRIMARY_NAMESPACE,
				SPARK_SYNC_IN_NAMESPACE,
				&key,
			)
			.await
			.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

			incoming.push(bytes_to_record(&data)?);
		}

		// Sort by revision ascending (server order)
		incoming.sort_by_key(|r| r.revision);
		incoming.truncate(limit as usize);

		// Build IncomingChange with old_state from sync_state
		let mut results = Vec::new();
		for record in incoming {
			let old_state = self.read_sync_state(&record.id).await?;
			results.push(IncomingChange { new_state: record, old_state });
		}

		Ok(results)
	}

	async fn get_latest_outgoing_change(&self) -> Result<Option<OutgoingChange>, StorageError> {
		let mut keys =
			KVStore::list(self.store.as_ref(), SPARK_PRIMARY_NAMESPACE, SPARK_SYNC_OUT_NAMESPACE)
				.await
				.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		if keys.is_empty() {
			return Ok(None);
		}

		// Sort descending to get the most recent
		keys.sort();
		let key = keys.last().unwrap();

		let data = KVStore::read(
			self.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_SYNC_OUT_NAMESPACE,
			key,
		)
		.await
		.map_err(|e| StorageError::Implementation(format!("{e:?}")))?;

		let v: serde_json::Value = serde_json::from_slice(&data)
			.map_err(|e| StorageError::Serialization(format!("{e:?}")))?;

		let record_type = v["record_type"].as_str().unwrap_or_default().to_string();
		let data_id = v["data_id"].as_str().unwrap_or_default().to_string();

		let change = RecordChange {
			id: RecordId::new(record_type.clone(), data_id.clone()),
			schema_version: v["schema_version"].as_str().unwrap_or_default().to_string(),
			updated_fields: serde_json::from_value(v["updated_fields"].clone())
				.map_err(|e| StorageError::Serialization(format!("{e:?}")))?,
			local_revision: v["local_revision"].as_u64().unwrap_or(0),
		};

		let parent = self.read_sync_state(&RecordId::new(record_type, data_id)).await?;

		Ok(Some(OutgoingChange { change, parent }))
	}

	async fn update_record_from_incoming(&self, record: Record) -> Result<(), StorageError> {
		// Update sync_state with the processed record
		self.write_sync_state(&record).await?;

		// Update the committed server revision
		self.update_server_revision(record.revision).await?;

		Ok(())
	}
}

fn is_token_payment(payment: &Payment) -> bool {
	payment.method == PaymentMethod::Token
		|| matches!(payment.details, Some(PaymentDetails::Token { .. }))
}

fn effective_conversion_info<'a>(
	payment: &'a Payment, metadata: Option<&'a PaymentMetadata>,
) -> Option<&'a ConversionInfo> {
	metadata.and_then(|m| m.conversion_info.as_ref()).or(match &payment.details {
		Some(PaymentDetails::Spark { conversion_info, .. })
		| Some(PaymentDetails::Token { conversion_info, .. })
		| Some(PaymentDetails::Lightning { conversion_info, .. }) => conversion_info.as_ref(),
		_ => None,
	})
}

fn matches_conversion_filter(info: Option<&ConversionInfo>, filter: &ConversionFilter) -> bool {
	match filter {
		ConversionFilter::AmmRefundNeeded => {
			matches!(info, Some(ConversionInfo::Amm { status: ConversionStatus::RefundNeeded, .. }))
		},
		ConversionFilter::OrchestraPending => matches!(
			info,
			Some(ConversionInfo::Orchestra { status, .. })
				if !matches!(
					status,
					ConversionStatus::Completed
						| ConversionStatus::Failed
						| ConversionStatus::Refunded
				)
		),
		ConversionFilter::BoltzPending => matches!(
			info,
			Some(ConversionInfo::Boltz { status, .. })
				if !matches!(
					status,
					ConversionStatus::Completed
						| ConversionStatus::Failed
						| ConversionStatus::Refunded
				)
		),
	}
}

fn matches_payment_details_filter(
	payment: &Payment, metadata: Option<&PaymentMetadata>, filter: &StoragePaymentDetailsFilter,
) -> bool {
	match filter {
		StoragePaymentDetailsFilter::Spark { htlc_status, conversion_filter } => {
			let is_spark = (payment.method == PaymentMethod::Spark
				|| matches!(payment.details, Some(PaymentDetails::Spark { .. })))
				&& !is_token_payment(payment);
			if !is_spark {
				return false;
			}
			if let Some(statuses) = htlc_status {
				if !statuses.is_empty() {
					let matched = matches!(
						&payment.details,
						Some(PaymentDetails::Spark { htlc_details: Some(htlc), .. })
							if statuses.contains(&htlc.status)
					);
					if !matched {
						return false;
					}
				}
			}
			if let Some(cf) = conversion_filter {
				if !matches_conversion_filter(effective_conversion_info(payment, metadata), cf) {
					return false;
				}
			}
			true
		},
		StoragePaymentDetailsFilter::Token { conversion_filter, tx_hash, tx_type } => {
			if !is_token_payment(payment) {
				return false;
			}
			if let Some(expected_hash) = tx_hash {
				let matched = matches!(
					&payment.details,
					Some(PaymentDetails::Token { tx_hash, .. }) if tx_hash == expected_hash
				);
				if !matched {
					return false;
				}
			}
			if let Some(expected_type) = tx_type {
				let matched = matches!(
					&payment.details,
					Some(PaymentDetails::Token { tx_type, .. }) if tx_type == expected_type
				);
				if !matched {
					return false;
				}
			}
			if let Some(cf) = conversion_filter {
				if !matches_conversion_filter(effective_conversion_info(payment, metadata), cf) {
					return false;
				}
			}
			true
		},
		StoragePaymentDetailsFilter::Lightning { htlc_status, conversion_filter } => {
			let is_lightning = payment.method == PaymentMethod::Lightning
				|| matches!(payment.details, Some(PaymentDetails::Lightning { .. }));
			if !is_lightning {
				return false;
			}
			if let Some(statuses) = htlc_status {
				if !statuses.is_empty() {
					let matched = matches!(
						&payment.details,
						Some(PaymentDetails::Lightning { htlc_details, .. })
							if statuses.contains(&htlc_details.status)
					);
					if !matched {
						return false;
					}
				}
			}
			if let Some(cf) = conversion_filter {
				if !matches_conversion_filter(effective_conversion_info(payment, metadata), cf) {
					return false;
				}
			}
			true
		},
	}
}

fn matches_list_payments_request(
	payment: &Payment, metadata: Option<&PaymentMetadata>, request: &StorageListPaymentsRequest,
) -> bool {
	if metadata.and_then(|m| m.parent_payment_id.as_ref()).is_some() {
		return false;
	}
	if let Some(ref type_filter) = request.type_filter {
		if !type_filter.is_empty() && !type_filter.contains(&payment.payment_type) {
			return false;
		}
	}
	if let Some(ref status_filter) = request.status_filter {
		if !status_filter.is_empty() && !status_filter.contains(&payment.status) {
			return false;
		}
	}
	if let Some(from_ts) = request.from_timestamp {
		if payment.timestamp < from_ts {
			return false;
		}
	}
	if let Some(to_ts) = request.to_timestamp {
		if payment.timestamp >= to_ts {
			return false;
		}
	}
	if let Some(ref asset_filter) = request.asset_filter {
		match asset_filter {
			AssetFilter::Bitcoin => {
				if is_token_payment(payment) {
					return false;
				}
			},
			AssetFilter::Token { token_identifier } => {
				if !is_token_payment(payment) {
					return false;
				}
				if let Some(identifier) = token_identifier {
					let matched = matches!(
						&payment.details,
						Some(PaymentDetails::Token { metadata, .. })
							if metadata.identifier == *identifier
					);
					if !matched {
						return false;
					}
				}
			},
		}
	}
	if let Some(ref details_filters) = request.payment_details_filter {
		if !details_filters.is_empty()
			&& !details_filters.iter().any(|f| matches_payment_details_filter(payment, metadata, f))
		{
			return false;
		}
	}
	true
}

#[cfg(test)]
mod tests {
	use super::*;
	use ldk_node::io::sqlite_store::SqliteStore;
	use std::collections::HashSet;
	use std::path::PathBuf;
	use std::time::{SystemTime, UNIX_EPOCH};

	fn test_store() -> (SparkStore, PathBuf) {
		let path = std::env::temp_dir().join(format!(
			"orange-sdk-spark-store-test-{}",
			SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
		));
		let store = SqliteStore::new(path.clone(), Some("orange.sqlite".to_string()), None)
			.expect("sqlite store");
		(SparkStore::new(Arc::new(store)), path)
	}

	fn record(record_type: &str, data_id: &str, revision: u64) -> Record {
		Record {
			id: RecordId::new(record_type.to_string(), data_id.to_string()),
			schema_version: "1".to_string(),
			data: HashMap::new(),
			revision,
		}
	}

	fn payment(status: breez_sdk_spark::PaymentStatus) -> Payment {
		Payment {
			id: "payment_1".to_string(),
			payment_type: breez_sdk_spark::PaymentType::Receive,
			status,
			amount: 1000,
			fees: 0,
			timestamp: 123,
			method: breez_sdk_spark::PaymentMethod::Spark,
			details: None,
			conversion_details: None,
		}
	}

	#[tokio::test]
	async fn legacy_deposit_payments_migrate_and_recover_without_duplicate_events() {
		use breez_sdk_spark::{PaymentStatus, Storage};
		let (store, path) = test_store();
		let legacy = serde_json::json!({
			"id": "old_deposit", "payment_type": "Receive", "status": "Completed",
			"amount": 1000, "fees": 10, "timestamp": 123, "method": "Deposit",
			"details": {"Deposit": {"tx_id": "funding_tx"}}, "conversion_details": null,
		});
		assert!(serde_json::from_value::<Payment>(legacy.clone()).is_err());
		KVStore::write(
			store.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_PAYMENTS_NAMESPACE,
			"old_deposit",
			serde_json::to_vec(&legacy).unwrap(),
		)
		.await
		.unwrap();
		let mut current = payment(PaymentStatus::Completed);
		current.method = breez_sdk_spark::PaymentMethod::Deposit;
		current.details =
			Some(PaymentDetails::Deposit { tx_id: "current_tx".to_string(), vout: 7 });
		store.apply_payment_update(current.clone()).await.unwrap();
		store
			.set_cached_item(
				"sync_offset".to_string(),
				serde_json::json!({"offset": 42, "last_synced_final_token_payment_id": "token_payment"}).to_string(),
			)
			.await
			.unwrap();
		store.migrate_deposit_details().await.unwrap();
		assert_eq!(
			store.list_payments(StorageListPaymentsRequest::default()).await.unwrap().len(),
			2
		);
		let mut migrated = store.get_payment_by_id("old_deposit".to_string()).await.unwrap();
		assert_eq!(migrated.status, PaymentStatus::Completed);
		assert_eq!(migrated.amount, 1000);
		assert_eq!(migrated.fees, 10);
		assert_eq!(migrated.timestamp, 123);
		assert!(migrated.details.is_none());
		let sync: serde_json::Value = serde_json::from_str(
			&store.get_cached_item("sync_offset".to_string()).await.unwrap().unwrap(),
		)
		.unwrap();
		assert_eq!(
			sync,
			serde_json::json!({"offset": 0, "last_synced_final_token_payment_id": "token_payment"})
		);
		assert_eq!(
			serde_json::to_value(store.get_payment_by_id(current.id.clone()).await.unwrap())
				.unwrap(),
			serde_json::to_value(current).unwrap()
		);

		// A resync supplies the actual output index without emitting payment success twice.
		migrated.details =
			Some(PaymentDetails::Deposit { tx_id: "funding_tx".to_string(), vout: 3 });
		assert!(!store.apply_payment_update(migrated.clone()).await.unwrap());
		store
			.set_cached_item("sync_offset".to_string(), "{\"offset\":99}".to_string())
			.await
			.unwrap();
		let reopened = SparkStore::new(Arc::clone(&store.store));
		reopened.migrate_deposit_details().await.unwrap();
		assert_eq!(
			reopened.get_cached_item("sync_offset".to_string()).await.unwrap().as_deref(),
			Some("{\"offset\":99}")
		);
		assert_eq!(
			serde_json::to_value(reopened.get_payment_by_id(migrated.id.clone()).await.unwrap())
				.unwrap(),
			serde_json::to_value(migrated).unwrap()
		);
		drop(reopened);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test]
	async fn payment_updates_preserve_terminal_status_and_enrich_details() {
		use breez_sdk_spark::{PaymentStatus, Storage};
		let (store, path) = test_store();
		for terminal in [PaymentStatus::Completed, PaymentStatus::Failed] {
			let mut pending = payment(PaymentStatus::Pending);
			pending.id = format!("payment_{terminal:?}");
			assert!(store.apply_payment_update(pending.clone()).await.unwrap());
			assert!(!store.apply_payment_update(pending.clone()).await.unwrap());
			let mut completed = pending.clone();
			completed.status = terminal;
			assert!(store.apply_payment_update(completed.clone()).await.unwrap());

			completed.details = Some(PaymentDetails::Spark {
				invoice_details: None,
				htlc_details: None,
				conversion_info: None,
			});
			assert!(!store.apply_payment_update(completed.clone()).await.unwrap());
			assert!(!store.apply_payment_update(pending.clone()).await.unwrap());
			pending.status = if terminal == PaymentStatus::Completed {
				PaymentStatus::Failed
			} else {
				PaymentStatus::Completed
			};
			assert!(!store.apply_payment_update(pending).await.unwrap());
			let stored = store.get_payment_by_id(completed.id).await.unwrap();
			assert_eq!(stored.status, terminal);
			assert!(stored.details.is_some());
		}
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn concurrent_payment_updates_emit_once() {
		use breez_sdk_spark::{PaymentStatus, Storage};
		let (store, path) = test_store();
		let mut handles = Vec::new();
		for _ in 0..32 {
			let store = store.clone();
			handles.push(tokio::spawn(async move {
				store.apply_payment_update(payment(PaymentStatus::Completed)).await.unwrap()
			}));
		}
		let mut events = 0;
		for handle in handles {
			events += usize::from(handle.await.unwrap());
		}
		assert_eq!(events, 1);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test]
	async fn deposit_updates_preserve_claims_and_reject_stale_refunds() {
		use breez_sdk_spark::{InstantClaimStatus, RefundState, Storage};
		let (store, path) = test_store();
		// Existing deposits predate the new optional fields.
		let legacy = serde_json::json!({
			"txid": "deposit", "vout": 0, "amount_sats": 1000, "is_mature": false,
			"refund_tx": null, "refund_tx_id": null, "claim_error": null,
		});
		KVStore::write(
			store.store.as_ref(),
			SPARK_PRIMARY_NAMESPACE,
			SPARK_DEPOSITS_NAMESPACE,
			"deposit_0",
			serde_json::to_vec(&legacy).unwrap(),
		)
		.await
		.unwrap();
		let deposit = store.list_deposits().await.unwrap().pop().unwrap();
		assert!(deposit.refund_state.is_none());
		assert!(deposit.instant_claim_status.is_none());

		let claim = InstantClaimStatus::Submitted { claim_id: "claim".to_string() };
		store
			.update_deposit(
				"deposit".to_string(),
				0,
				UpdateDepositPayload::InstantClaim { status: claim.clone() },
			)
			.await
			.unwrap();
		let pending = RefundState::BroadcastPending { last_error: None };
		store
			.update_deposit(
				"deposit".to_string(),
				0,
				UpdateDepositPayload::Refund {
					refund_txid: "new_refund".to_string(),
					refund_tx: "signed_tx".to_string(),
					state: pending.clone(),
				},
			)
			.await
			.unwrap();
		store
			.update_deposit(
				"deposit".to_string(),
				0,
				UpdateDepositPayload::RefundBroadcastState {
					refund_txid: "old_refund".to_string(),
					state: RefundState::Broadcast,
				},
			)
			.await
			.unwrap();
		store.add_deposit("deposit".to_string(), 0, 1000, true).await.unwrap();
		let deposit = store.list_deposits().await.unwrap().pop().unwrap();
		assert_eq!(deposit.refund_state, Some(pending));
		assert_eq!(deposit.instant_claim_status, Some(claim));
		assert_eq!(deposit.refund_tx.as_deref(), Some("signed_tx"));
		assert!(deposit.is_mature);
		store
			.update_deposit(
				"deposit".to_string(),
				0,
				UpdateDepositPayload::RefundBroadcastState {
					refund_txid: "new_refund".to_string(),
					state: RefundState::Broadcast,
				},
			)
			.await
			.unwrap();
		assert_eq!(
			store.list_deposits().await.unwrap()[0].refund_state,
			Some(RefundState::Broadcast)
		);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[tokio::test]
	async fn cross_chain_swaps_round_trip_and_filter_by_provider_and_state() {
		use breez_sdk_spark::Storage;
		let (store, path) = test_store();
		assert!(
			store
				.get_cross_chain_swap("boltz".to_string(), "missing".to_string())
				.await
				.unwrap()
				.is_none()
		);
		for (provider, id, is_terminal) in [
			("boltz", "same_id", false),
			("orchestra", "same_id", false),
			("boltz", "finished", true),
		] {
			store
				.set_cross_chain_swap(StoredCrossChainSwap {
					provider: provider.to_string(),
					id: id.to_string(),
					is_terminal,
					updated_at: 123,
					data: "opaque_data".to_string(),
					secrets: "ciphertext".to_string(),
				})
				.await
				.unwrap();
		}
		let mut swap = store
			.get_cross_chain_swap("boltz".to_string(), "same_id".to_string())
			.await
			.unwrap()
			.unwrap();
		assert_eq!(swap.data, "opaque_data");
		assert_eq!(swap.secrets, "ciphertext");
		assert_eq!(
			store.list_active_cross_chain_swaps("boltz".to_string()).await.unwrap().len(),
			1
		);
		swap.is_terminal = true;
		swap.updated_at = 456;
		store.set_cross_chain_swap(swap).await.unwrap();
		assert!(store.list_active_cross_chain_swaps("boltz".to_string()).await.unwrap().is_empty());
		assert_eq!(
			store.list_active_cross_chain_swaps("orchestra".to_string()).await.unwrap().len(),
			1
		);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[test]
	fn record_id_key_distinguishes_underscore_in_type_vs_data_id() {
		let a = RecordId::new("foo".to_string(), "bar_baz".to_string());
		let b = RecordId::new("foo_bar".to_string(), "baz".to_string());

		assert_ne!(record_id_key(&a), record_id_key(&b));
	}

	#[test]
	fn incoming_record_key_distinguishes_underscore_in_type_vs_data_id() {
		let a = record("foo", "bar_baz", 7);
		let b = record("foo_bar", "baz", 7);

		assert_ne!(incoming_record_key(&a), incoming_record_key(&b));
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn next_local_revision_is_unique_under_concurrency() {
		let (store, path) = test_store();
		let mut handles = Vec::new();

		for _ in 0..32 {
			let store = store.clone();
			handles.push(tokio::spawn(async move {
				store.next_local_revision().await.expect("next local revision")
			}));
		}

		let mut revisions = Vec::new();
		for handle in handles {
			revisions.push(handle.await.expect("revision task"));
		}

		let unique: HashSet<_> = revisions.iter().copied().collect();
		assert_eq!(unique.len(), revisions.len(), "duplicate revisions: {revisions:?}");
		assert_eq!(unique.len(), 32);

		drop(store);
		let _ = std::fs::remove_dir_all(path);
	}

	#[test]
	fn oversized_keys_use_bounded_hash_key() {
		let id = RecordId::new("a".repeat(KVSTORE_NAMESPACE_KEY_MAX_LEN), "b".to_string());
		let key = record_id_key(&id);

		assert!(key.len() <= KVSTORE_NAMESPACE_KEY_MAX_LEN);
		assert!(key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
	}

	#[tokio::test]
	async fn list_payments_applies_all_storage_filters() {
		use breez_sdk_spark::{
			PaymentStatus, PaymentType, SparkHtlcDetails, SparkHtlcStatus, Storage, TokenMetadata,
			TokenTransactionType,
		};

		let (store, path) = test_store();

		let btc_lightning = Payment {
			id: "btc-ln".to_string(),
			payment_type: PaymentType::Receive,
			status: PaymentStatus::Completed,
			amount: 50_000,
			fees: 100,
			timestamp: 1_000,
			method: PaymentMethod::Lightning,
			details: Some(PaymentDetails::Lightning {
				description: None,
				invoice: "lnbc1...".to_string(),
				destination_pubkey: "02".to_string(),
				htlc_details: SparkHtlcDetails {
					payment_hash: "aa".repeat(32),
					preimage: None,
					expiry_time: 0,
					status: SparkHtlcStatus::PreimageShared,
				},
				lnurl_pay_info: None,
				lnurl_withdraw_info: None,
				lnurl_receive_metadata: None,
				conversion_info: None,
			}),
			conversion_details: None,
		};

		let btc_spark_pending = Payment {
			id: "btc-spark".to_string(),
			payment_type: PaymentType::Send,
			status: PaymentStatus::Pending,
			amount: 10_000,
			fees: 0,
			timestamp: 2_000,
			method: PaymentMethod::Spark,
			details: Some(PaymentDetails::Spark {
				invoice_details: None,
				htlc_details: Some(SparkHtlcDetails {
					payment_hash: "bb".repeat(32),
					preimage: None,
					expiry_time: 0,
					status: SparkHtlcStatus::WaitingForPreimage,
				}),
				conversion_info: None,
			}),
			conversion_details: None,
		};

		let token_payment = Payment {
			id: "token-1".to_string(),
			payment_type: PaymentType::Receive,
			status: PaymentStatus::Completed,
			amount: 1_000_000_000_000_000_000u128, // 10^18 base units (> 2.1e15 sats)
			fees: 0,
			timestamp: 3_000,
			method: PaymentMethod::Token,
			details: Some(PaymentDetails::Token {
				metadata: TokenMetadata {
					identifier: "tok-usdb".to_string(),
					issuer_public_key: "02".to_string(),
					name: "USDB".to_string(),
					ticker: "USDB".to_string(),
					decimals: 18,
					max_supply: 0,
					is_freezable: false,
				},
				tx_hash: "txhash-1".to_string(),
				tx_type: TokenTransactionType::Transfer,
				invoice_details: None,
				conversion_info: None,
			}),
			conversion_details: None,
		};

		let child_payment = Payment {
			id: "child-1".to_string(),
			payment_type: PaymentType::Send,
			status: PaymentStatus::Completed,
			amount: 1_000,
			fees: 0,
			timestamp: 4_000,
			method: PaymentMethod::Spark,
			details: None,
			conversion_details: None,
		};

		for p in [&btc_lightning, &btc_spark_pending, &token_payment, &child_payment] {
			store.apply_payment_update(p.clone()).await.unwrap();
		}
		store
			.insert_payment_metadata(
				child_payment.id.clone(),
				PaymentMetadata {
					parent_payment_id: Some(btc_lightning.id.clone()),
					..Default::default()
				},
			)
			.await
			.unwrap();

		// AssetFilter::Bitcoin excludes token payments AND child payments.
		let btc_only = store
			.list_payments(StorageListPaymentsRequest {
				asset_filter: Some(AssetFilter::Bitcoin),
				..Default::default()
			})
			.await
			.unwrap();
		let btc_ids: Vec<&str> = btc_only.iter().map(|p| p.id.as_str()).collect();
		assert_eq!(btc_ids, vec!["btc-spark", "btc-ln"]);

		// AssetFilter::Token filters by token identifier.
		let tok_match = store
			.list_payments(StorageListPaymentsRequest {
				asset_filter: Some(AssetFilter::Token {
					token_identifier: Some("tok-usdb".to_string()),
				}),
				..Default::default()
			})
			.await
			.unwrap();
		assert_eq!(tok_match.len(), 1);
		assert_eq!(tok_match[0].id, "token-1");

		let tok_miss = store
			.list_payments(StorageListPaymentsRequest {
				asset_filter: Some(AssetFilter::Token {
					token_identifier: Some("other-token".to_string()),
				}),
				..Default::default()
			})
			.await
			.unwrap();
		assert!(tok_miss.is_empty());

		// type_filter + status_filter + timestamp range [1000, 3000)
		let filtered = store
			.list_payments(StorageListPaymentsRequest {
				type_filter: Some(vec![PaymentType::Receive]),
				status_filter: Some(vec![PaymentStatus::Completed]),
				from_timestamp: Some(1_000),
				to_timestamp: Some(3_000),
				..Default::default()
			})
			.await
			.unwrap();
		assert_eq!(filtered.len(), 1);
		assert_eq!(filtered[0].id, "btc-ln");

		// payment_details_filter for Spark HTLC status and Token tx_hash/tx_type
		let details_filtered = store
			.list_payments(StorageListPaymentsRequest {
				payment_details_filter: Some(vec![
					StoragePaymentDetailsFilter::Spark {
						htlc_status: Some(vec![SparkHtlcStatus::WaitingForPreimage]),
						conversion_filter: None,
					},
					StoragePaymentDetailsFilter::Token {
						conversion_filter: None,
						tx_hash: Some("txhash-1".to_string()),
						tx_type: Some(TokenTransactionType::Transfer),
					},
				]),
				sort_ascending: Some(true),
				..Default::default()
			})
			.await
			.unwrap();
		let detail_ids: Vec<&str> = details_filtered.iter().map(|p| p.id.as_str()).collect();
		assert_eq!(detail_ids, vec!["btc-spark", "token-1"]);

		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}
}
