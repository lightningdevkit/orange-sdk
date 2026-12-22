//! An implementation of `TrustedWalletInterface` using the Cashu (CDK) SDK.

use crate::bitcoin::hex::DisplayHex;
use crate::logging::Logger;
use crate::runtime::Runtime;
use crate::store::{PaymentId, TxMetadataStore, TxStatus};
use crate::trusted_wallet::{
	Payment, PreparedPartialPayment, TrustedError, TrustedWalletInterface,
};
use crate::{Event, EventQueue, InitFailure, Seed, WalletConfig};

use crate::dyn_store::DynStore;
use ldk_node::bitcoin::hashes::sha256::Hash as Sha256;
use ldk_node::bitcoin::hashes::{Hash, HashEngine};
use ldk_node::bitcoin::hex::FromHex;
use ldk_node::lightning::offers::offer::{Amount as OfferAmount, Offer};
use ldk_node::lightning::util::logger::Logger as _;
use ldk_node::lightning::{log_error, log_info, log_warn};
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::lightning_types::payment::{PaymentHash, PaymentPreimage};

use bitcoin_payment_instructions::PaymentMethod;
use bitcoin_payment_instructions::amount::Amount;

use cdk::amount::SplitTarget;
use cdk::nuts::nut00::{PaymentMethod as CdkPaymentMethod, ProofsMethods};
use cdk::nuts::nut23::Amountless;
use cdk::nuts::{CurrencyUnit, MeltOptions, MeltQuoteState, Proof};
use cdk::wallet::types::{Transaction, TransactionDirection, TransactionStatus};
use cdk::wallet::{MeltQuote, MintQuote, Wallet};
use cdk::{Amount as CdkAmount, StreamExt};

use graduated_rebalancer::ReceivedLightningPayment;

use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot, watch};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Cashu KV store implementation
pub mod cashu_store;

use cashu_store::{
	CashuKvDatabase, read_has_recovered, read_mpp_quote_ids, write_has_recovered,
	write_mpp_quote_ids,
};

/// Configuration for the Cashu wallet
#[derive(Debug, Clone)]
pub struct CashuConfig {
	/// The mint URL to connect to
	pub mint_url: String,
	/// The currency unit to use (typically Sat)
	pub unit: CurrencyUnit,
	/// Optional npub.cash URL for lightning address support (e.g., `https://npubx.cash`)
	pub npubcash_url: Option<String>,
}

/// A wallet implementation using the Cashu (CDK) SDK.
#[derive(Clone)]
pub struct Cashu {
	cashu_wallet: Arc<Wallet>,
	unit: CurrencyUnit,
	shutdown_sender: watch::Sender<()>,
	payment_success_sender: watch::Sender<()>,
	payment_success_flag: watch::Receiver<()>,
	logger: Arc<Logger>,
	supports_bolt12: Arc<std::sync::atomic::AtomicBool>,
	supports_mpp: Arc<std::sync::atomic::AtomicBool>,
	mint_quote_sender: mpsc::Sender<MintQuote>,
	event_queue: Arc<EventQueue>,
	tx_metadata: TxMetadataStore,
	runtime: Arc<Runtime>,
	store: Arc<dyn DynStore>,
	mpp_quote_ids: Arc<RwLock<HashSet<String>>>,
	mpp_quote_persist_lock: Arc<TokioMutex<()>>,
	prepared_mpp_quotes: Arc<TokioMutex<HashMap<(String, CdkAmount), String>>>,
	npubcash_url: Option<String>,
	npub: Option<String>,
}

impl TrustedWalletInterface for Cashu {
	fn get_balance(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			let balance = self.cashu_wallet.total_balance().await.map_err(|e| {
				TrustedError::WalletOperationFailed(format!("Failed to get balance: {e}"))
			})?;

			convert_amount(balance, &self.unit)
		})
	}

	fn get_reusable_receive_uri(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<String, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			if !self.supports_bolt12.load(std::sync::atomic::Ordering::Relaxed) {
				return Err(TrustedError::UnsupportedOperation(
					"Cashu mint does not support BOLT 12".to_owned(),
				));
			}

			let mint_quote = self
				.cashu_wallet
				.mint_quote(CdkPaymentMethod::BOLT12, None, None, None)
				.await
				.map_err(|e| {
					TrustedError::WalletOperationFailed(format!("Failed to create mint quote: {e}"))
				})?;

			// Send the quote to monitoring channel - if it fails, log but don't fail the operation
			if let Err(e) = self.mint_quote_sender.send(mint_quote.clone()).await {
				log_error!(
					self.logger,
					"Failed to send mint quote {} for monitoring: {e}",
					mint_quote.id
				);
			}

			Ok(mint_quote.request)
		})
	}

	fn get_bolt11_invoice(
		&self, amount: Option<Amount>,
	) -> Pin<Box<dyn Future<Output = Result<Bolt11Invoice, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			match amount {
				None => Err(TrustedError::UnsupportedOperation(
					"Cashu does not support amount-less invoices".to_owned(),
				)),
				Some(a) if a == Amount::ZERO => Err(TrustedError::UnsupportedOperation(
					"Cashu does not support amount-less invoices".to_owned(),
				)),
				Some(a) => {
					let cdk_amount = match self.unit {
						CurrencyUnit::Sat => {
							CdkAmount::from(a.sats().map_err(|()| TrustedError::AmountError)?)
						},
						CurrencyUnit::Msat => CdkAmount::from(a.milli_sats()),
						_ => {
							return Err(TrustedError::Other(format!(
								"Unsupported currency unit {:?} for Cashu wallet",
								self.unit
							)));
						},
					};
					let quote = self
						.cashu_wallet
						.mint_quote(CdkPaymentMethod::BOLT11, Some(cdk_amount), None, None)
						.await
						.map_err(|e| {
							TrustedError::WalletOperationFailed(format!(
								"Failed to create mint quote: {e}"
							))
						})?;

					// Get the invoice from the quote
					let invoice = Bolt11Invoice::from_str(&quote.request).map_err(|e| {
						TrustedError::Other(format!("Failed to parse invoice: {e}"))
					})?;

					// Send the quote to monitoring channel - if it fails, log but don't fail the operation
					let id = quote.id.clone();
					if let Err(e) = self.mint_quote_sender.send(quote).await {
						log_error!(
							self.logger,
							"Failed to send mint quote {id} for monitoring: {e}",
						);
					}

					Ok(invoice)
				},
			}
		})
	}

	fn list_payments(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Vec<Payment>, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			let transactions = self.cashu_wallet.list_transactions(None).await.map_err(|e| {
				TrustedError::WalletOperationFailed(format!("Failed to list transactions: {e}"))
			})?;

			Self::convert_transactions_to_payments(transactions, &self.unit)
		})
	}

	fn estimate_fee(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			match method {
				PaymentMethod::LightningBolt11(invoice) => {
					let melt_options = bolt11_melt_options(&invoice, amount)?;
					let quote = self
						.cashu_wallet
						.melt_quote(
							CdkPaymentMethod::BOLT11,
							invoice.to_string(),
							melt_options,
							None,
						)
						.await
						.map_err(|e| {
							TrustedError::WalletOperationFailed(format!(
								"Failed to get melt quote: {e}"
							))
						})?;

					// The fee is in the quote
					let quote_fee = convert_amount(quote.fee_reserve, &self.unit)?;
					let input_fee =
						self.estimate_input_fee(quote.amount + quote.fee_reserve).await?;
					Ok(quote_fee.saturating_add(input_fee))
				},
				PaymentMethod::LightningBolt12(offer) => {
					let melt_options = bolt12_melt_options(&offer, amount)?;
					let quote = self
						.cashu_wallet
						.melt_quote(CdkPaymentMethod::BOLT12, offer.to_string(), melt_options, None)
						.await
						.map_err(|e| {
							TrustedError::WalletOperationFailed(format!(
								"Failed to get melt quote: {e}"
							))
						})?;

					// The fee is in the quote
					let quote_fee = convert_amount(quote.fee_reserve, &self.unit)?;
					let input_fee =
						self.estimate_input_fee(quote.amount + quote.fee_reserve).await?;
					Ok(quote_fee.saturating_add(input_fee))
				},
				PaymentMethod::OnChain(_) => Err(TrustedError::UnsupportedOperation(
					"Cashu mint does not support onchain".to_owned(),
				)),
			}
		})
	}

	fn pay(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<[u8; 32], TrustedError>> + Send + '_>> {
		Box::pin(async move {
			let mut payment_hash: Option<PaymentHash> = None;

			let quote = match method {
				PaymentMethod::LightningBolt11(invoice) => {
					payment_hash = Some(invoice.payment_hash());
					let invoice_str = invoice.to_string();
					let melt_options = bolt11_melt_options(&invoice, amount)?;
					let expected_amount = amount_to_cdk_quote_amount(amount, &self.unit)?;

					// Reuse an active Unpaid non-MPP quote for this exact invoice and amount
					// (e.g. from `estimate_fee`), skipping Pending, reserved, mismatched-amount,
					// and partial MPP quotes.
					let quotes = self.cashu_wallet.get_active_melt_quotes().await.map_err(|e| {
						TrustedError::WalletOperationFailed(format!(
							"Failed to get active melt quotes: {e}"
						))
					})?;
					let active_quote = {
						let mpp_ids = self.mpp_quote_ids.read().unwrap();
						select_reusable_melt_quote(
							quotes,
							&invoice_str,
							expected_amount,
							&self.unit,
							&mpp_ids,
						)
					};

					match active_quote {
						Some(q) => q,
						None => {
							let q = self
								.cashu_wallet
								.melt_quote(
									CdkPaymentMethod::BOLT11,
									invoice_str,
									melt_options,
									None,
								)
								.await
								.map_err(|e| {
									TrustedError::WalletOperationFailed(format!(
										"Failed to create melt quote: {e}"
									))
								})?;
							if q.amount != expected_amount {
								return Err(TrustedError::AmountError);
							}
							q
						},
					}
				},
				PaymentMethod::LightningBolt12(offer) => {
					if !self.supports_bolt12.load(std::sync::atomic::Ordering::Relaxed) {
						return Err(TrustedError::UnsupportedOperation(
							"Cashu mint does not support BOLT 12".to_owned(),
						));
					}

					let melt_options = bolt12_melt_options(&offer, amount)?;
					let expected_amount = amount_to_cdk_quote_amount(amount, &self.unit)?;

					let q = self
						.cashu_wallet
						.melt_quote(CdkPaymentMethod::BOLT12, offer.to_string(), melt_options, None)
						.await
						.map_err(|e| {
							TrustedError::WalletOperationFailed(format!(
								"Failed to create melt quote: {e}"
							))
						})?;
					if q.amount != expected_amount {
						return Err(TrustedError::AmountError);
					}
					q
				},
				PaymentMethod::OnChain(_) => {
					return Err(TrustedError::UnsupportedOperation(
						"Cashu mint does not support onchain".to_owned(),
					));
				},
			};

			// Convert quote ID to a 32-byte array for consistency
			// We'll use the quote ID as the payment identifier
			let payment_id = Self::id_to_32_byte_array(&quote.id);

			// Execute the melt in a background task; do not block on it succeeding/failing.
			self.spawn_melt(quote.id.clone(), payment_id, payment_hash);

			Ok(payment_id)
		})
	}

	fn supports_partial_payments(&self) -> bool {
		// Partial MPP payments require the mint to advertise NUT-15 support for BOLT 11 in our unit.
		self.supports_mpp.load(std::sync::atomic::Ordering::Relaxed)
	}

	fn max_partial_payment_amount(
		&self, invoice: Bolt11Invoice, max_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>> {
		Box::pin(async move {
			if !self.supports_mpp.load(std::sync::atomic::Ordering::Relaxed) {
				return Err(TrustedError::UnsupportedOperation(
					"Cashu mint does not support partial (MPP) payments".to_owned(),
				));
			}

			let proofs = self.cashu_wallet.get_unspent_proofs().await.map_err(|e| {
				TrustedError::WalletOperationFailed(format!("Failed to get unspent proofs: {e}"))
			})?;
			let balance = proofs.total_amount().map_err(|e| {
				TrustedError::WalletOperationFailed(format!("Failed to sum unspent proofs: {e}"))
			})?;
			if balance == CdkAmount::ZERO {
				return Ok(Amount::ZERO);
			}

			let max_cdk = balance.min(amount_to_cdk_quote_amount(max_amount, &self.unit)?);
			let input_fee = self
				.cashu_wallet
				.get_proofs_fee(&proofs)
				.await
				.map_err(|e| {
					TrustedError::WalletOperationFailed(format!(
						"Failed to calculate proof input fee: {e}"
					))
				})?
				.total;

			let Some(mut candidate) = max_cdk.checked_sub(input_fee) else {
				return Ok(Amount::ZERO);
			};
			if candidate == CdkAmount::ZERO {
				return Ok(Amount::ZERO);
			}

			let invoice_str = invoice.to_string();
			let mut attempted = HashSet::new();

			const MAX_MPP_QUOTE_ATTEMPTS: usize = 8;
			for _ in 0..MAX_MPP_QUOTE_ATTEMPTS {
				if candidate == CdkAmount::ZERO || !attempted.insert(candidate) {
					break;
				}
				let candidate_amount = convert_amount(candidate, &self.unit)?;
				let melt_options = Some(MeltOptions::new_mpp(candidate_amount.milli_sats()));
				let quote = self
					.cashu_wallet
					.melt_quote(CdkPaymentMethod::BOLT11, invoice_str.clone(), melt_options, None)
					.await
					.map_err(|e| {
						TrustedError::WalletOperationFailed(format!(
							"Failed to create MPP melt quote: {e}"
						))
					})?;
				self.record_mpp_quote_id(&quote.id).await;

				let required_with_input = quote
					.amount
					.checked_add(quote.fee_reserve)
					.and_then(|v| v.checked_add(input_fee));
				if required_with_input.is_none_or(|n| n > balance) {
					let fees = quote.fee_reserve.checked_add(input_fee);
					let next = fees.and_then(|f| balance.checked_sub(f));
					let Some(mut next_candidate) = next else {
						return Ok(Amount::ZERO);
					};
					next_candidate = next_candidate.min(max_cdk);
					if next_candidate >= candidate {
						next_candidate = CdkAmount::from(u64::from(candidate) / 2);
					}
					candidate = next_candidate;
					continue;
				}

				match self.cashu_wallet.prepare_melt(&quote.id, HashMap::new()).await {
					Ok(prepared) => {
						if let Err(e) = prepared.cancel().await {
							log_error!(
								self.logger,
								"Failed to cancel probe prepare_melt for MPP quote {}: {e}",
								quote.id
							);
							return Err(TrustedError::WalletOperationFailed(format!(
								"Failed to release probe MPP melt reservation: {e}"
							)));
						}
						let mut cache = self.prepared_mpp_quotes.lock().await;
						// Replace any stale entries for this invoice and bound cache size.
						cache.retain(|(inv, _), _| inv != &invoice_str);
						if cache.len() >= 16 {
							cache.clear();
						}
						cache.insert((invoice_str, quote.amount), quote.id);
						return convert_amount(quote.amount, &self.unit);
					},
					Err(cdk::Error::InsufficientFunds) => {
						// Account for any swap/output fees that `prepare_melt` needed beyond raw
						// input fees and retry with a smaller partial amount.
						let est_fee_cdk = self
							.estimate_input_fee(quote.amount + quote.fee_reserve)
							.await
							.ok()
							.and_then(|f| amount_to_cdk_quote_amount(f, &self.unit).ok())
							.unwrap_or(input_fee);
						let total_fees = quote
							.fee_reserve
							.checked_add(est_fee_cdk)
							.unwrap_or_else(|| CdkAmount::from(u64::MAX));
						let mut next_candidate =
							balance.checked_sub(total_fees).unwrap_or(CdkAmount::ZERO).min(max_cdk);
						if next_candidate >= candidate {
							next_candidate =
								CdkAmount::from(u64::from(candidate).saturating_sub(1));
						}
						candidate = next_candidate;
					},
					Err(e) => {
						return Err(TrustedError::WalletOperationFailed(format!(
							"Failed to prepare MPP melt quote: {e}"
						)));
					},
				}
			}

			Ok(Amount::ZERO)
		})
	}

	fn prepare_pay_partial(
		&self, invoice: Bolt11Invoice, partial_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<PreparedPartialPayment, TrustedError>> + Send + '_>>
	{
		Box::pin(async move {
			if !self.supports_mpp.load(std::sync::atomic::Ordering::Relaxed) {
				return Err(TrustedError::UnsupportedOperation(
					"Cashu mint does not support partial (MPP) payments".to_owned(),
				));
			}

			let invoice_str = invoice.to_string();
			let expected_amount = amount_to_cdk_quote_amount(partial_amount, &self.unit)?;
			let payment_hash = Some(invoice.payment_hash());

			let cached_quote_id = self
				.prepared_mpp_quotes
				.lock()
				.await
				.remove(&(invoice_str.clone(), expected_amount));
			let quote_id = if let Some(cached_id) = cached_quote_id {
				let active = self.cashu_wallet.get_active_melt_quotes().await.map_err(|e| {
					TrustedError::WalletOperationFailed(format!(
						"Failed to get active melt quotes: {e}"
					))
				})?;
				let still_usable = active.iter().any(|q| {
					q.id == cached_id
						&& q.request == invoice_str
						&& q.amount == expected_amount
						&& q.state == MeltQuoteState::Unpaid
						&& q.used_by_operation.is_none()
				});
				if still_usable {
					cached_id
				} else {
					let melt_options = Some(MeltOptions::new_mpp(partial_amount.milli_sats()));
					let quote = self
						.cashu_wallet
						.melt_quote(CdkPaymentMethod::BOLT11, invoice_str, melt_options, None)
						.await
						.map_err(|e| {
							TrustedError::WalletOperationFailed(format!(
								"Failed to create MPP melt quote: {e}"
							))
						})?;
					self.record_mpp_quote_id(&quote.id).await;
					if quote.amount != expected_amount {
						return Err(TrustedError::AmountError);
					}
					quote.id
				}
			} else {
				// An MPP melt declares the partial amount this mint should pay toward the invoice;
				// the remainder is paid out of the lightning wallet over the same payment hash.
				let melt_options = Some(MeltOptions::new_mpp(partial_amount.milli_sats()));
				let quote = self
					.cashu_wallet
					.melt_quote(CdkPaymentMethod::BOLT11, invoice_str, melt_options, None)
					.await
					.map_err(|e| {
						TrustedError::WalletOperationFailed(format!(
							"Failed to create MPP melt quote: {e}"
						))
					})?;
				self.record_mpp_quote_id(&quote.id).await;
				if quote.amount != expected_amount {
					return Err(TrustedError::AmountError);
				}
				quote.id
			};

			let payment_id = Self::id_to_32_byte_array(&quote_id);
			// Prepare synchronously (reserving proofs and validating balance + fee reserve + input
			// fees) and gate confirmation on the returned `PreparedPartialPayment` handle.
			self.spawn_prepared_melt(quote_id, payment_id, payment_hash).await
		})
	}

	fn pay_partial(
		&self, invoice: Bolt11Invoice, partial_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<[u8; 32], TrustedError>> + Send + '_>> {
		Box::pin(async move {
			let prepared = self.prepare_pay_partial(invoice, partial_amount).await?;
			let payment_id = prepared.payment_id;
			prepared.confirm();
			Ok(payment_id)
		})
	}

	fn await_payment_success(
		&self, payment_hash: [u8; 32],
	) -> Pin<Box<dyn Future<Output = Option<ReceivedLightningPayment>> + Send + '_>> {
		Box::pin(async move {
			loop {
				let txs = self
					.cashu_wallet
					.list_transactions(Some(TransactionDirection::Outgoing))
					.await
					.ok()?;

				let hex = payment_hash.to_lower_hex_string();
				let tx = txs.iter().find(|tx| {
					tx.status == TransactionStatus::Completed
						&& tx.metadata.get(PAYMENT_HASH_METADATA_KEY).is_some_and(|h| h == &hex)
				});

				if let Some(tx) = tx {
					let payment_id = Self::id_to_32_byte_array(tx.quote_id.as_ref().expect("safe"));
					return Some(ReceivedLightningPayment {
						id: payment_id,
						fee_paid_msat: Some(convert_amount(tx.fee, &self.unit).ok()?.milli_sats()),
					});
				}

				self.await_payment_success().await;
			}
		})
	}

	fn get_lightning_address(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Option<String>, TrustedError>> + Send + '_>> {
		Box::pin(async {
			match (&self.npubcash_url, &self.npub) {
				(Some(url), Some(npub)) => {
					let domain = url.trim_start_matches("https://").trim_start_matches("http://");
					Ok(Some(format!("{npub}@{domain}")))
				},
				_ => Ok(None),
			}
		})
	}

	fn register_lightning_address(
		&self, _name: String,
	) -> Pin<Box<dyn Future<Output = Result<(), TrustedError>> + Send + '_>> {
		Box::pin(async {
			if self.npubcash_url.is_none() {
				return Err(TrustedError::UnsupportedOperation(
					"npubcash_url is not configured".to_string(),
				));
			}
			// npub.cash addresses are deterministic from the Nostr keys,
			// and set_mint_url is called during init. Nothing to do here.
			Ok(())
		})
	}

	fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
		Box::pin(async move {
			log_info!(self.logger, "Stopping Cashu wallet");
			let _ = self.shutdown_sender.send(());
		})
	}
}

const PAYMENT_HASH_METADATA_KEY: &str = "payment_hash";

impl Cashu {
	pub(crate) async fn init(
		config: &WalletConfig, cashu_config: CashuConfig, store: Arc<dyn DynStore>,
		event_queue: Arc<EventQueue>, tx_metadata: TxMetadataStore, logger: Arc<Logger>,
		runtime: Arc<Runtime>,
	) -> Result<Self, InitFailure> {
		match &cashu_config.unit {
			CurrencyUnit::Sat | CurrencyUnit::Msat => {},
			unit => {
				return Err(InitFailure::TrustedFailure(TrustedError::Other(format!(
					"Unsupported currency unit {unit} for Cashu wallet"
				))));
			},
		}

		// Create the seed from the configuration
		let seed: [u8; 64] = match &config.seed {
			Seed::Seed64(bytes) => {
				// Hash the seed to make sure it does not conflict with the lightning keys
				let seed = Sha256::hash(bytes);
				let mut seed_array = [0u8; 64];
				// Copy the 32-byte hash twice to fill 64 bytes
				seed_array[..32].copy_from_slice(seed.as_byte_array());
				seed_array[32..].copy_from_slice(seed.as_byte_array());
				seed_array
			},
			Seed::Mnemonic { mnemonic, passphrase } => {
				// Use the mnemonic directly as seed
				mnemonic.to_seed(passphrase.as_deref().unwrap_or(""))
			},
		};

		let db = Arc::new(CashuKvDatabase::new(Arc::clone(&store)).await.map_err(|e| {
			InitFailure::TrustedFailure(TrustedError::Other(format!(
				"Failed to create Cashu database: {e}"
			)))
		})?);

		// Create the Cashu wallet
		let cashu_wallet = Arc::new(
			Wallet::new(&cashu_config.mint_url, cashu_config.unit.clone(), db, seed, None)
				.map_err(|e| {
					InitFailure::TrustedFailure(TrustedError::Other(format!(
						"Failed to create Cashu wallet: {e}"
					)))
				})?,
		);

		// Recover before exposing the wallet or starting tasks that create operations.
		// This must run on every open, independently of the seed-restore flag.
		let recovery = cashu_wallet.recover_incomplete_sagas().await.map_err(|e| {
			InitFailure::TrustedFailure(TrustedError::WalletOperationFailed(format!(
				"Failed to recover Cashu operations: {e}"
			)))
		})?;
		if recovery.failed != 0 {
			// A mint outage can fail individual recoveries. Keep their reservations
			// intact and allow access to the rest of the wallet, including LDK funds.
			log_warn!(
				logger,
				"Failed to recover {} Cashu operations; continuing startup, retry on next open",
				recovery.failed
			);
		}
		if !recovery.is_empty() {
			log_info!(
				logger,
				"Cashu recovery: {} recovered, {} compensated, {} still pending (retry on next startup)",
				recovery.recovered,
				recovery.compensated,
				recovery.skipped
			);
		}

		let supports_bolt12 = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let supports_mpp = Arc::new(std::sync::atomic::AtomicBool::new(false));
		{
			let w = Arc::clone(&cashu_wallet);
			let bolt12_flag = Arc::clone(&supports_bolt12);
			let mpp_flag = Arc::clone(&supports_mpp);
			let unit = cashu_config.unit.clone();
			runtime.spawn_cancellable_background_task(async move {
				if let Some(info) = w.fetch_mint_info().await.ok().flatten() {
					if info.nuts.nut04.supported_methods().contains(&&CdkPaymentMethod::BOLT12) {
						bolt12_flag.store(true, std::sync::atomic::Ordering::Relaxed);
					}
					// NUT-15 advertises which (method, unit) pairs the mint will accept partial MPP
					// melts for.
					let mpp_supported = info
						.nuts
						.nut15
						.methods
						.iter()
						.any(|m| m.method == CdkPaymentMethod::BOLT11 && m.unit == unit);
					if mpp_supported {
						mpp_flag.store(true, std::sync::atomic::Ordering::Relaxed);
					}
				}
			});
		}

		let (shutdown_sender, mut shutdown_receiver) = watch::channel::<()>(());
		let (payment_success_sender, payment_success_flag) = watch::channel(());

		// Create channel for mint quote monitoring with bounded capacity
		let (mint_quote_sender, mut mint_quote_receiver) = mpsc::channel::<MintQuote>(32);

		// Start mint quote monitoring task
		let wallet_for_monitoring = Arc::clone(&cashu_wallet);
		let logger_for_monitoring = Arc::clone(&logger);
		let eq_for_monitoring = Arc::clone(&event_queue);
		let rt_for_monitoring = Arc::clone(&runtime);
		runtime.spawn_cancellable_background_task(async move {
			loop {
				tokio::select! {
					_ = shutdown_receiver.changed() => {
						log_info!(logger_for_monitoring, "Mint quote monitoring loop shutdown signal received");
						return;
					}
					Some(mint_quote) = mint_quote_receiver.recv() => {
						log_info!(logger_for_monitoring, "Received mint quote for monitoring: {}", mint_quote.id);

						// Start monitoring this quote
						let wallet = Arc::clone(&wallet_for_monitoring);
						let event_queue = Arc::clone(&eq_for_monitoring);
						let logger = Arc::clone(&logger_for_monitoring);
						rt_for_monitoring.spawn_cancellable_background_task(async move {
							if let Err(e) = Self::monitor_mint_quote(wallet, event_queue, &logger, mint_quote).await {
								log_error!(logger, "Failed to monitor mint quote: {e:?}");
							}
						});
					}
				}
			}
		});

		if let Ok(pending_mints) = cashu_wallet.get_active_mint_quotes().await {
			for pending_mint in pending_mints {
				let id = pending_mint.id.clone();
				if let Err(e) = mint_quote_sender.send(pending_mint).await {
					log_error!(
						logger,
						"Failed to send pending mint quote {id} for monitoring: {e}",
					);
				}
			}
		}

		// spawn background task to check all pending mint quotes
		let c = Arc::clone(&cashu_wallet);
		let l = Arc::clone(&logger);
		runtime.spawn_cancellable_background_task(async move {
			if let Err(e) = c.check_all_mint_quotes().await {
				log_error!(l, "Failed to check pending mint quotes: {e}");
			}
		});

		// spawn background task to recover funds if first time initializing
		let has_recovered = read_has_recovered(&store).await?;
		if !has_recovered {
			let w = Arc::clone(&cashu_wallet);
			let l = Arc::clone(&logger);
			let s = Arc::clone(&store);
			runtime.spawn_background_task(async move {
				match w.restore().await {
					Err(e) => {
						log_error!(l, "Failed to restore cashu mint: {e}");
					},
					Ok(restored) => {
						if restored.unspent > cdk::Amount::ZERO {
							log_info!(l, "Restored cashu mint: {}: {:#?}", w.mint_url, restored);
						}
						if let Err(e) = write_has_recovered(&s, true).await {
							log_error!(l, "Failed to write has_recovered flag: {e:?}");
						}
					},
				}
			});
		}

		// Load tracked MPP melt quote IDs and prune any that are no longer active. Treat a
		// corrupt defense-in-depth index as empty rather than blocking wallet startup.
		let mut mpp_quote_ids = match read_mpp_quote_ids(&store).await {
			Ok(ids) => ids,
			Err(e) => {
				log_warn!(
					logger,
					"Failed to read MPP melt quote IDs; starting with empty set: {e:?}"
				);
				HashSet::new()
			},
		};
		if !mpp_quote_ids.is_empty() {
			if let Ok(active_melts) = cashu_wallet.get_active_melt_quotes().await {
				let active_ids: HashSet<String> = active_melts.into_iter().map(|q| q.id).collect();
				let orig_len = mpp_quote_ids.len();
				mpp_quote_ids.retain(|id| active_ids.contains(id));
				if mpp_quote_ids.len() != orig_len {
					if let Err(e) = write_mpp_quote_ids(&store, &mpp_quote_ids).await {
						log_warn!(logger, "Failed to prune MPP melt quote IDs: {e:?}");
					}
				}
			}
		}

		// Initialize npub.cash if configured
		let npubcash_url = cashu_config.npubcash_url.clone();
		let mut npub: Option<String> = None;

		if let Some(ref url) = npubcash_url {
			npub = Some(Self::npub_from_wallet(&cashu_wallet).map_err(|e| {
				InitFailure::TrustedFailure(TrustedError::WalletOperationFailed(format!(
					"Failed to derive npub: {e}"
				)))
			})?);

			// Enable npub.cash and start polling in background to avoid blocking init
			let wallet_for_npubcash = Arc::clone(&cashu_wallet);
			let sender_for_npubcash = mint_quote_sender.clone();
			let logger_for_npubcash = Arc::clone(&logger);
			let mut shutdown_for_npubcash = shutdown_sender.subscribe();
			let url = url.clone();
			runtime.spawn_cancellable_background_task(async move {
				if let Err(e) = wallet_for_npubcash.enable_npubcash(url.clone()).await {
					log_error!(logger_for_npubcash, "Failed to enable npub.cash: {e}");
					return;
				}
				log_info!(logger_for_npubcash, "npub.cash enabled with URL: {url}");

				let poll_interval = Duration::from_secs(30);
				let mut interval = tokio::time::interval(poll_interval);
				loop {
					tokio::select! {
						_ = shutdown_for_npubcash.changed() => {
							log_info!(logger_for_npubcash, "npub.cash polling shutdown");
							return;
						}
						_ = interval.tick() => {
							match wallet_for_npubcash.sync_npubcash_quotes().await {
								Ok(quotes) => {
									for quote in quotes {
										if matches!(quote.state, cdk::nuts::MintQuoteState::Paid) {
											let id = quote.id.clone();
											if let Err(e) = sender_for_npubcash.send(quote).await {
												log_error!(
													logger_for_npubcash,
													"Failed to send npub.cash quote {id} for monitoring: {e}"
												);
											}
										}
									}
								},
								Err(e) => {
									log_error!(
										logger_for_npubcash,
										"Failed to sync npub.cash quotes: {e}"
									);
								},
							}
						}
					}
				}
			});
		}

		Ok(Cashu {
			cashu_wallet,
			unit: cashu_config.unit,
			shutdown_sender,
			payment_success_sender,
			payment_success_flag,
			logger,
			supports_bolt12,
			supports_mpp,
			mint_quote_sender,
			event_queue,
			tx_metadata,
			runtime,
			store,
			mpp_quote_ids: Arc::new(RwLock::new(mpp_quote_ids)),
			mpp_quote_persist_lock: Arc::new(TokioMutex::new(())),
			prepared_mpp_quotes: Arc::new(TokioMutex::new(HashMap::new())),
			npubcash_url,
			npub,
		})
	}

	/// Derive the npub (bech32-encoded Nostr public key) from CDK's NIP-06 NpubCash keys.
	fn npub_from_wallet(cashu_wallet: &Wallet) -> Result<String, String> {
		use ldk_node::bitcoin::bech32::{Bech32, Hrp, encode};

		let keys = cashu_wallet
			.get_npubcash_keys()
			.map_err(|e| format!("Failed to get npub.cash keys: {e}"))?;
		let xonly_bytes = keys.public_key().to_bytes();
		let hrp = Hrp::parse("npub").expect("valid hrp");
		encode::<Bech32>(hrp, &xonly_bytes).map_err(|e| format!("bech32 encode: {e}"))
	}

	async fn record_mpp_quote_id(&self, quote_id: &str) {
		let _persist_guard = self.mpp_quote_persist_lock.lock().await;
		let snapshot = {
			let mut ids = self.mpp_quote_ids.write().unwrap();
			if !ids.insert(quote_id.to_string()) {
				return;
			}
			ids.clone()
		};
		if let Err(e) = write_mpp_quote_ids(&self.store, &snapshot).await {
			log_warn!(self.logger, "Failed to persist MPP melt quote ID {quote_id}: {e:?}");
		}
	}

	/// Executes a previously-created melt quote in a background task, emitting a
	/// [`PaymentSuccessful`] or [`PaymentFailed`] event when it completes. The payment is not
	/// awaited; this only kicks off the melt.
	///
	/// [`PaymentSuccessful`]: crate::event::Event::PaymentSuccessful
	/// [`PaymentFailed`]: crate::event::Event::PaymentFailed
	fn spawn_melt(
		&self, quote_id: String, payment_id: [u8; 32], payment_hash: Option<PaymentHash>,
	) {
		let cashu_wallet = Arc::clone(&self.cashu_wallet);
		let unit = self.unit.clone();
		let logger = Arc::clone(&self.logger);
		let event_queue = Arc::clone(&self.event_queue);
		let tx_metadata = self.tx_metadata.clone();
		let payment_success_sender = self.payment_success_sender.clone();
		self.runtime.spawn_background_task(async move {
			let mut metadata = HashMap::new();
			if let Some(hash) = &payment_hash {
				metadata.insert(PAYMENT_HASH_METADATA_KEY.to_string(), hash.to_string());
			}

			let melt_result = async {
				let prepared = cashu_wallet.prepare_melt(&quote_id, metadata).await?;
				prepared.confirm().await
			}
			.await;
			Self::handle_melt_result(
				melt_result,
				&quote_id,
				payment_id,
				payment_hash,
				&unit,
				&logger,
				&event_queue,
				&tx_metadata,
				&payment_success_sender,
			)
			.await;
		});
	}

	/// Prepares a melt quote synchronously (reserving proofs and checking fees/balance) and waits
	/// for a commit/cancel signal before confirming it in a background task. If preparation fails,
	/// the caller drops before receiving the handle, or the handle is cancelled, reserved proofs
	/// are released cleanly without submitting an orphaned melt or emitting `PaymentFailed`.
	async fn spawn_prepared_melt(
		&self, quote_id: String, payment_id: [u8; 32], payment_hash: Option<PaymentHash>,
	) -> Result<PreparedPartialPayment, TrustedError> {
		let cashu_wallet = Arc::clone(&self.cashu_wallet);
		let unit = self.unit.clone();
		let logger = Arc::clone(&self.logger);
		let event_queue = Arc::clone(&self.event_queue);
		let tx_metadata = self.tx_metadata.clone();
		let payment_success_sender = self.payment_success_sender.clone();
		let (ready_tx, ready_rx) = oneshot::channel::<Result<(), cdk::Error>>();
		let (commit_tx, commit_rx) = oneshot::channel::<bool>();
		self.runtime.spawn_background_task(async move {
			let mut metadata = HashMap::new();
			if let Some(hash) = &payment_hash {
				metadata.insert(PAYMENT_HASH_METADATA_KEY.to_string(), hash.to_string());
			}

			let prepared = match cashu_wallet.prepare_melt(&quote_id, metadata).await {
				Ok(prepared) => {
					if ready_tx.send(Ok(())).is_err() {
						// Caller was dropped/cancelled before receiving the prepared handle.
						if let Err(e) = prepared.cancel().await {
							log_error!(
								logger,
								"Failed to cancel dropped prepared melt for quote {quote_id}: {e}"
							);
						}
						return;
					}
					prepared
				},
				Err(e) => {
					let _ = ready_tx.send(Err(e));
					return;
				},
			};

			match commit_rx.await {
				Ok(true) => {
					let melt_result = prepared.confirm().await;
					Self::handle_melt_result(
						melt_result,
						&quote_id,
						payment_id,
						payment_hash,
						&unit,
						&logger,
						&event_queue,
						&tx_metadata,
						&payment_success_sender,
					)
					.await;
				},
				Ok(false) | Err(_) => {
					if let Err(e) = prepared.cancel().await {
						log_error!(
							logger,
							"Failed to cancel prepared melt for quote {quote_id}: {e}"
						);
					}
				},
			}
		});

		match ready_rx.await {
			Ok(Ok(())) => Ok(PreparedPartialPayment::two_phase(payment_id, commit_tx)),
			Ok(Err(cdk::Error::InsufficientFunds)) => Err(TrustedError::InsufficientFunds),
			Ok(Err(e)) => {
				Err(TrustedError::WalletOperationFailed(format!("Failed to prepare melt: {e}")))
			},
			Err(_) => Err(TrustedError::WalletOperationFailed(
				"Melt preparation task terminated unexpectedly".to_owned(),
			)),
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn handle_melt_result(
		melt_result: Result<cdk::types::FinalizedMelt, cdk::Error>, quote_id: &str,
		payment_id: [u8; 32], payment_hash: Option<PaymentHash>, unit: &CurrencyUnit,
		logger: &Logger, event_queue: &EventQueue, tx_metadata: &TxMetadataStore,
		payment_success_sender: &watch::Sender<()>,
	) {
		match melt_result {
			Ok(res) => {
				match res.state() {
					MeltQuoteState::Paid => {
						log_info!(logger, "Successfully sent for quote: {quote_id}");

						let payment_id = PaymentId::Trusted(payment_id);
						let is_rebalance = {
							let map = tx_metadata.read();
							map.get(&payment_id).is_some_and(|m| m.ty.is_rebalance())
						};
						if is_rebalance {
							// make sure we still send payment success
							payment_success_sender.send(()).unwrap();
							return;
						}

						let preimage: Option<PaymentPreimage> = match res.payment_proof() {
							Some(str) => match FromHex::from_hex(str) {
								Ok(b) => Some(PaymentPreimage(b)),
								Err(e) => {
									log_error!(
										logger,
										"Failed to decode preimage ({:?}) for quote {quote_id}: {e}",
										res.payment_proof()
									);
									None
								},
							},
							None => {
								// Expected for same-mint payments: when the melt's
								// bolt11 destination is a mint quote on this same
								// mint, cdk-mintd settles internally — no Lightning
								// payment occurs, so there is no preimage to return.
								// The success path below already tolerates None
								// (hash falls back to the invoice payment_hash).
								log_info!(
									logger,
									"Melt for quote {quote_id} settled without a preimage (internal/same-mint settlement)"
								);
								None
							},
						};

						let hash = match payment_hash {
							Some(hash) => hash,
							None => {
								match preimage {
									Some(pre) => {
										let hash = Sha256::hash(&pre.0);
										PaymentHash(hash.to_byte_array())
									},
									None => {
										log_error!(
											logger,
											"Melt succeeded but no payment hash or preimage for quote: {quote_id}"
										);
										PaymentHash([0u8; 32]) // Placeholder, should not happen
									},
								}
							},
						};

						let payment_preimage = preimage.unwrap_or(PaymentPreimage([0u8; 32]));

						if tx_metadata.set_preimage(payment_id, payment_preimage.0).await.is_err() {
							log_error!(logger, "Failed to set preimage for payment {payment_id:?}");
						}

						let fee_paid_msat = match melt_fee_paid_msat(res.fee_paid(), unit) {
							Ok(fee_msat) => Some(fee_msat),
							Err(e) => {
								log_error!(
									logger,
									"Failed to convert fee paid for quote {quote_id}: {e:?}"
								);
								None
							},
						};
						let _ = event_queue
							.add_event(Event::PaymentSuccessful {
								payment_id,
								payment_hash: hash,
								payment_preimage,
								fee_paid_msat,
							})
							.await;

						payment_success_sender.send(()).unwrap();
					},
					MeltQuoteState::Failed => {
						log_error!(logger, "Melt failed for quote: {quote_id}");
						let payment_id = PaymentId::Trusted(payment_id);
						let is_rebalance = {
							let map = tx_metadata.read();
							map.get(&payment_id).is_some_and(|m| m.ty.is_rebalance())
						};

						if !is_rebalance {
							let _ = event_queue
								.add_event(Event::PaymentFailed {
									payment_id,
									payment_hash,
									reason: None,
								})
								.await;
						}
					},
					state => {
						log_error!(logger, "Melt in unknown state {state} for quote: {quote_id}");
						// todo should we watch for it to complete?
					},
				}
			},
			Err(e) => {
				log_error!(logger, "Failed to melt quote {quote_id}: {e}");
				let payment_id = PaymentId::Trusted(payment_id);
				let is_rebalance = {
					let map = tx_metadata.read();
					map.get(&payment_id).is_some_and(|m| m.ty.is_rebalance())
				};

				if !is_rebalance {
					let _ = event_queue
						.add_event(Event::PaymentFailed { payment_id, payment_hash, reason: None })
						.await;
				}
			},
		}
	}

	/// Convert an ID string to a 32-byte array
	///
	/// This is a helper function to avoid code duplication when converting various ID types
	/// (transaction IDs, quote IDs, etc.) to a fixed-size 32-byte array for consistency.
	fn id_to_32_byte_array(id: &str) -> [u8; 32] {
		let mut id_array = [0u8; 32];
		let id_bytes = id.as_bytes();
		let copy_len = std::cmp::min(id_bytes.len(), 32);
		id_array[..copy_len].copy_from_slice(&id_bytes[..copy_len]);
		id_array
	}

	fn convert_transactions_to_payments(
		transactions: Vec<Transaction>, unit: &CurrencyUnit,
	) -> Result<Vec<Payment>, TrustedError> {
		let mut outgoing_quotes: HashMap<String, usize> = HashMap::new();
		let mut selected: Vec<Transaction> = Vec::new();
		// CDK retains each retry under its saga ID, while Orange identifies an
		// outgoing payment by quote. A settled attempt wins; otherwise expose the
		// newest attempt. UUIDv7 saga IDs break ties in second-resolution timestamps.
		let priority = |tx: &Transaction| {
			(tx.status == TransactionStatus::Completed, tx.timestamp, tx.saga_id)
		};
		for transaction in transactions {
			if transaction.direction == TransactionDirection::Outgoing {
				if let Some(quote_id) = &transaction.quote_id {
					if let Some(&index) = outgoing_quotes.get(quote_id) {
						if priority(&transaction) > priority(&selected[index]) {
							selected[index] = transaction;
						}
						continue;
					}
					outgoing_quotes.insert(quote_id.clone(), selected.len());
				}
			}
			// Reusable incoming quotes can represent multiple actual receipts.
			selected.push(transaction);
		}
		selected.into_iter().map(|tx| Self::convert_transaction_to_payment(tx, unit)).collect()
	}

	/// Convert a CDK Transaction to a Payment struct
	fn convert_transaction_to_payment(
		transaction: Transaction, unit: &CurrencyUnit,
	) -> Result<Payment, TrustedError> {
		// Convert transaction ID to a 32-byte array
		let id = transaction.quote_id.ok_or(TrustedError::WalletOperationFailed(
			"Missing quote ID in transaction".to_owned(),
		))?;
		let payment_id = Self::id_to_32_byte_array(&id);

		// Convert amounts - CDK amounts are u64 representing sats
		let amount = convert_amount(transaction.amount, unit)?;
		let fee = convert_amount(transaction.fee, unit)?;

		let outbound = transaction.direction == TransactionDirection::Outgoing;

		let status = match transaction.status {
			TransactionStatus::Pending => TxStatus::Pending,
			TransactionStatus::Completed => TxStatus::Completed,
			TransactionStatus::Failed => TxStatus::Failed,
		};

		// Convert timestamp to Duration since epoch
		let time_since_epoch = Duration::from_secs(transaction.timestamp);

		Ok(Payment { id: payment_id, amount, fee, status, outbound, time_since_epoch })
	}

	/// Monitor a mint quote and automatically mint tokens when the quote is paid
	async fn monitor_mint_quote(
		wallet: Arc<Wallet>, event_queue: Arc<EventQueue>, logger: &Logger, mint_quote: MintQuote,
	) -> Result<(), TrustedError> {
		log_info!(logger, "Starting monitoring for mint quote: {}", mint_quote.id);

		// Wait for the mint quote to be paid and mint the tokens
		let mut stream = wallet.proof_stream(mint_quote.clone(), SplitTarget::default(), None);
		while let Some(proofs) = stream.next().await {
			let proofs =
				proofs.map_err(|e| TrustedError::Other(format!("Failed mint proofs: {e}")))?;
			log_info!(
				logger,
				"Successfully minted {} proofs for quote: {}",
				proofs.len(),
				mint_quote.id
			);

			let event = match mint_quote_received_event(&mint_quote, &proofs) {
				Ok(event) => event,
				Err(e) => {
					log_error!(
						logger,
						"Failed to build PaymentReceived event for mint quote {}: {e:?}",
						mint_quote.id
					);
					continue;
				},
			};

			// Send a PaymentReceived event; log and keep monitoring reusable quotes if queueing fails.
			if let Err(e) = event_queue.add_event(event).await {
				log_error!(
					logger,
					"Failed to add PaymentReceived event for mint quote {}: {e}",
					mint_quote.id
				);
				continue;
			}

			log_info!(logger, "Sent PaymentReceived event for mint quote: {}", mint_quote.id);
		}
		Ok(())
	}

	async fn estimate_input_fee(&self, input_amount: CdkAmount) -> Result<Amount, TrustedError> {
		let proofs = self.cashu_wallet.get_unspent_proofs().await.map_err(|e| {
			TrustedError::WalletOperationFailed(format!("Failed to get unspent proofs: {e}"))
		})?;

		let mut counts_by_keyset = HashMap::new();
		for proof in proofs {
			*counts_by_keyset.entry(proof.keyset_id).or_insert(0_u64) += 1;
		}

		let mut fee = Amount::ZERO;
		for (keyset_id, proof_count) in counts_by_keyset {
			let keyset_fee =
				self.cashu_wallet.calculate_fee(proof_count, keyset_id).await.map_err(|e| {
					TrustedError::WalletOperationFailed(format!(
						"Failed to calculate input fee: {e}"
					))
				})?;
			fee = fee.saturating_add(convert_amount(keyset_fee, &self.unit)?);
		}

		let active_keyset = self.cashu_wallet.active_keyset().await.map_err(|e| {
			TrustedError::WalletOperationFailed(format!("Failed to get active keyset: {e}"))
		})?;
		let fee_and_amounts =
			self.cashu_wallet.get_keyset_fees_and_amounts_by_id(active_keyset.id).await.map_err(
				|e| {
					TrustedError::WalletOperationFailed(format!(
						"Failed to get keyset fee amounts: {e}"
					))
				},
			)?;
		let output_count = input_amount.split(&fee_and_amounts).map_err(|e| {
			TrustedError::WalletOperationFailed(format!(
				"Failed to calculate melt output count: {e}"
			))
		})?;
		let output_fee = self
			.cashu_wallet
			.calculate_fee(output_count.len() as u64, active_keyset.id)
			.await
			.map_err(|e| {
				TrustedError::WalletOperationFailed(format!("Failed to calculate output fee: {e}"))
			})?;
		fee = fee.saturating_add(convert_amount(output_fee, &self.unit)?);

		Ok(fee)
	}

	pub(crate) async fn await_payment_success(&self) {
		let mut flag = self.payment_success_flag.clone();
		flag.mark_unchanged();
		let _ = flag.changed().await;
	}
}

fn convert_amount(cdk_amount: CdkAmount, unit: &CurrencyUnit) -> Result<Amount, TrustedError> {
	match unit {
		CurrencyUnit::Sat => {
			Amount::from_sats(cdk_amount.into()).map_err(|_| TrustedError::AmountError)
		},
		CurrencyUnit::Msat => {
			Amount::from_milli_sats(cdk_amount.into()).map_err(|_| TrustedError::AmountError)
		},
		unit => {
			Err(TrustedError::Other(format!("Unsupported currency unit {unit} for Cashu wallet")))
		},
	}
}

fn amount_to_cdk_quote_amount(
	amount: Amount, unit: &CurrencyUnit,
) -> Result<CdkAmount, TrustedError> {
	match unit {
		CurrencyUnit::Sat => Ok(CdkAmount::from(amount.milli_sats() / 1_000)),
		CurrencyUnit::Msat => Ok(CdkAmount::from(amount.milli_sats())),
		unit => {
			Err(TrustedError::Other(format!("Unsupported currency unit {unit} for Cashu wallet")))
		},
	}
}

fn bolt11_melt_options(
	invoice: &Bolt11Invoice, amount: Amount,
) -> Result<Option<MeltOptions>, TrustedError> {
	match invoice.amount_milli_satoshis() {
		Some(invoice_msat) => {
			if invoice_msat != amount.milli_sats() {
				return Err(TrustedError::AmountError);
			}
			Ok(None)
		},
		None => Ok(Some(MeltOptions::Amountless {
			amountless: Amountless { amount_msat: amount.milli_sats().into() },
		})),
	}
}

fn bolt12_melt_options(offer: &Offer, amount: Amount) -> Result<Option<MeltOptions>, TrustedError> {
	match offer.amount() {
		Some(OfferAmount::Bitcoin { amount_msats }) => {
			if amount_msats != amount.milli_sats() {
				return Err(TrustedError::AmountError);
			}
			Ok(None)
		},
		Some(OfferAmount::Currency { .. }) | None => Ok(Some(MeltOptions::Amountless {
			amountless: Amountless { amount_msat: amount.milli_sats().into() },
		})),
	}
}

fn select_reusable_melt_quote(
	quotes: Vec<MeltQuote>, invoice_str: &str, expected_amount: CdkAmount, unit: &CurrencyUnit,
	mpp_quote_ids: &HashSet<String>,
) -> Option<MeltQuote> {
	quotes.into_iter().find(|q| {
		q.payment_method == CdkPaymentMethod::BOLT11
			&& &q.unit == unit
			&& q.request == invoice_str
			&& q.state == MeltQuoteState::Unpaid
			&& q.used_by_operation.is_none()
			&& q.amount == expected_amount
			&& !mpp_quote_ids.contains(&q.id)
	})
}

fn melt_fee_paid_msat(fee_paid: CdkAmount, unit: &CurrencyUnit) -> Result<u64, TrustedError> {
	Ok(convert_amount(fee_paid, unit)?.milli_sats())
}

fn mint_quote_received_event(
	mint_quote: &MintQuote, proofs: &[Proof],
) -> Result<Event, TrustedError> {
	let payment_id = Cashu::id_to_32_byte_array(&mint_quote.id);

	let minted_amount = proofs
		.iter()
		.try_fold(CdkAmount::ZERO, |acc, proof| acc.checked_add(proof.amount))
		.ok_or(TrustedError::AmountError)?;
	let amount_msat = convert_amount(minted_amount, &mint_quote.unit)?.milli_sats();

	let payment_hash = if mint_quote.payment_method == CdkPaymentMethod::BOLT11 {
		let invoice = Bolt11Invoice::from_str(&mint_quote.request).map_err(|e| {
			TrustedError::Other(format!("Failed to parse invoice from mint quote: {e}"))
		})?;
		invoice.payment_hash()
	} else {
		// Reusable BOLT 12 offers and other non-BOLT 11 mint quotes do not embed a Lightning
		// payment hash in `mint_quote.request`. Derive a domain-separated, length-prefixed
		// synthetic hash from the quote id and minted proofs (note: not a Lightning payment hash)
		// so each payment on a reusable offer is distinct and the monitoring stream stays alive.
		const BOLT12_PAYMENT_HASH_DOMAIN: &[u8] = b"orange-sdk:cashu-bolt12-payment-hash:v1";
		let mut engine = Sha256::engine();
		engine.input(BOLT12_PAYMENT_HASH_DOMAIN);
		engine.input(&(mint_quote.id.len() as u64).to_be_bytes());
		engine.input(mint_quote.id.as_bytes());
		engine.input(&(proofs.len() as u64).to_be_bytes());
		for proof in proofs {
			let secret = proof.secret.as_bytes();
			engine.input(&(secret.len() as u64).to_be_bytes());
			engine.input(secret);
		}
		PaymentHash(Sha256::from_engine(engine).to_byte_array())
	};

	Ok(Event::PaymentReceived {
		payment_id: PaymentId::Trusted(payment_id),
		payment_hash,
		amount_msat,
		custom_records: vec![],
		lsp_fee_msats: None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use cdk::nuts::{Id, PublicKey as CdkPublicKey};
	use cdk::secret::Secret;
	use ldk_node::bitcoin::bech32::{Bech32, Hrp, encode};
	use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
	use ldk_node::io::sqlite_store::SqliteStore;
	use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};

	fn test_sqlite_store(name: &str) -> (std::path::PathBuf, Arc<dyn DynStore>) {
		let path = std::env::temp_dir().join(format!(
			"orange-sdk-cashu-{name}-{}",
			std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
		));
		let store = SqliteStore::new(path.clone(), Some("orange.sqlite".to_string()), None)
			.expect("sqlite store");
		(path, Arc::new(store))
	}

	fn dummy_bolt11(amount_msat: Option<u64>, payment_hash: [u8; 32]) -> Bolt11Invoice {
		let secp = Secp256k1::new();
		let sk = SecretKey::from_slice(&[7u8; 32]).unwrap();
		let mut builder = InvoiceBuilder::new(Currency::Regtest)
			.description("test".to_string())
			.payment_hash(PaymentHash(payment_hash))
			.payment_secret(ldk_node::lightning_types::payment::PaymentSecret([9u8; 32]))
			.current_timestamp()
			.min_final_cltv_expiry_delta(144);
		if let Some(msat) = amount_msat {
			builder = builder.amount_milli_satoshis(msat);
		}
		builder.build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &sk)).unwrap()
	}

	fn dummy_proof(amount: u64, secret: &str) -> Proof {
		let sk = SecretKey::from_slice(&[3u8; 32]).unwrap();
		let secp = Secp256k1::new();
		let pk = CdkPublicKey::from_slice(&sk.public_key(&secp).serialize()).unwrap();
		Proof::new(
			CdkAmount::from(amount),
			Id::from_str("009a1f293253e41e").unwrap(),
			Secret::new(secret.to_string()),
			pk,
		)
	}

	fn dummy_melt_quote(
		id: &str, request: &str, amount: u64, state: MeltQuoteState,
		used_by_operation: Option<String>,
	) -> MeltQuote {
		MeltQuote {
			id: id.to_string(),
			mint_url: None,
			unit: CurrencyUnit::Sat,
			amount: CdkAmount::from(amount),
			request: request.to_string(),
			fee_reserve: CdkAmount::from(2),
			state,
			expiry: u64::MAX,
			payment_proof: None,
			estimated_blocks: None,
			fee_index: None,
			payment_method: CdkPaymentMethod::BOLT11,
			used_by_operation,
			version: 0,
		}
	}

	#[tokio::test]
	async fn npub_from_wallet_matches_cdk_nip06_and_differs_from_legacy_seed_prefix() {
		let (path, store) = test_sqlite_store("npub-nip06");
		let db = Arc::new(CashuKvDatabase::new(Arc::clone(&store)).await.unwrap());
		let seed = [0x11u8; 64];
		let wallet =
			Wallet::new("https://mint.example.com", CurrencyUnit::Sat, db, seed, None).unwrap();

		let npub = Cashu::npub_from_wallet(&wallet).unwrap();

		// Expected NIP-06 npub derived by CDK 0.18.3
		let expected_sk = cdk::wallet::derive_npubcash_secret_key_from_seed(&seed).unwrap();
		let secp = Secp256k1::new();
		let (expected_xonly, _) = SecretKey::from_slice(&expected_sk.to_secret_bytes())
			.unwrap()
			.public_key(&secp)
			.x_only_public_key();
		let hrp = Hrp::parse("npub").unwrap();
		let expected_npub = encode::<Bech32>(hrp, &expected_xonly.serialize()).unwrap();

		// Legacy &seed[..32] npub that orange-sdk previously advertised
		let (legacy_xonly, _) =
			SecretKey::from_slice(&seed[..32]).unwrap().public_key(&secp).x_only_public_key();
		let legacy_npub = encode::<Bech32>(hrp, &legacy_xonly.serialize()).unwrap();

		assert_eq!(npub, expected_npub);
		assert_ne!(npub, legacy_npub);

		drop(wallet);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[test]
	fn select_reusable_melt_quote_rejects_mismatched_amount_pending_reserved_and_mpp() {
		let invoice = dummy_bolt11(None, [1u8; 32]).to_string();
		let mut mpp_ids = HashSet::new();
		mpp_ids.insert("q_mpp".to_string());

		let quotes = vec![
			// Earlier high-amount quote on amountless invoice: must not be matched for A_low.
			dummy_melt_quote("q_high", &invoice, 10_000, MeltQuoteState::Unpaid, None),
			// Pending quote with matching amount: must not be matched.
			dummy_melt_quote("q_pending", &invoice, 1_000, MeltQuoteState::Pending, None),
			// Reserved quote with matching amount: must not be matched.
			dummy_melt_quote(
				"q_reserved",
				&invoice,
				1_000,
				MeltQuoteState::Unpaid,
				Some("op-1".to_string()),
			),
			// Partial MPP quote with matching amount: must not be matched by full pay.
			dummy_melt_quote("q_mpp", &invoice, 1_000, MeltQuoteState::Unpaid, None),
			// Valid Unpaid unreserved non-MPP quote for exact requested amount.
			dummy_melt_quote("q_ok", &invoice, 1_000, MeltQuoteState::Unpaid, None),
		];

		let selected = select_reusable_melt_quote(
			quotes,
			&invoice,
			CdkAmount::from(1_000),
			&CurrencyUnit::Sat,
			&mpp_ids,
		);
		assert_eq!(selected.map(|q| q.id), Some("q_ok".to_string()));
	}

	#[test]
	fn bolt11_melt_options_only_sets_amountless_for_amountless_invoices() {
		let fixed = dummy_bolt11(Some(50_000), [2u8; 32]);
		assert!(
			bolt11_melt_options(&fixed, Amount::from_milli_sats(50_000).unwrap())
				.unwrap()
				.is_none()
		);
		assert!(matches!(
			bolt11_melt_options(&fixed, Amount::from_milli_sats(40_000).unwrap()),
			Err(TrustedError::AmountError)
		));

		let amountless = dummy_bolt11(None, [3u8; 32]);
		assert!(matches!(
			bolt11_melt_options(&amountless, Amount::from_milli_sats(25_000).unwrap()).unwrap(),
			Some(MeltOptions::Amountless { amountless: Amountless { amount_msat } })
				if amount_msat == CdkAmount::from(25_000)
		));
	}

	#[tokio::test]
	async fn mpp_quote_ids_persist_across_store_reopen() {
		let (path, store) = test_sqlite_store("mpp-ids");
		let mut ids = HashSet::new();
		ids.insert("mpp-quote-1".to_string());
		ids.insert("mpp-quote-2".to_string());
		write_mpp_quote_ids(&store, &ids).await.unwrap();

		let loaded = read_mpp_quote_ids(&store).await.unwrap();
		assert_eq!(loaded, ids);

		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}

	#[test]
	fn melt_fee_paid_msat_respects_currency_unit() {
		assert_eq!(melt_fee_paid_msat(CdkAmount::from(5), &CurrencyUnit::Sat).unwrap(), 5_000);
		assert_eq!(melt_fee_paid_msat(CdkAmount::from(5_000), &CurrencyUnit::Msat).unwrap(), 5_000);
	}

	#[test]
	fn mint_quote_received_event_uses_proof_amounts_and_unit_for_bolt11_and_bolt12() {
		let payment_hash = [0xabu8; 32];
		let invoice = dummy_bolt11(Some(250_000), payment_hash);
		let mint_url: cdk::mint_url::MintUrl = "https://mint.example.com".parse().unwrap();

		// Sat BOLT11 quote: 200 + 50 sats = 250_000 msats
		let sat_quote = MintQuote {
			id: "quote-sat-bolt11".to_string(),
			mint_url: mint_url.clone(),
			payment_method: CdkPaymentMethod::BOLT11,
			amount: Some(CdkAmount::from(250)),
			unit: CurrencyUnit::Sat,
			request: invoice.to_string(),
			state: cdk::nuts::MintQuoteState::Paid,
			expiry: u64::MAX,
			secret_key: None,
			amount_issued: CdkAmount::ZERO,
			amount_paid: CdkAmount::from(250),
			updated_at: 0,
			estimated_blocks: None,
			used_by_operation: None,
			version: 0,
		};
		let sat_proofs = vec![dummy_proof(200, "s1"), dummy_proof(50, "s2")];
		let sat_event = mint_quote_received_event(&sat_quote, &sat_proofs).unwrap();
		assert_eq!(
			sat_event,
			Event::PaymentReceived {
				payment_id: PaymentId::Trusted(Cashu::id_to_32_byte_array("quote-sat-bolt11")),
				payment_hash: PaymentHash(payment_hash),
				amount_msat: 250_000,
				custom_records: vec![],
				lsp_fee_msats: None,
			}
		);

		// Msat BOLT11 quote: 250_000 msats must NOT be inflated by 1,000x.
		let mut msat_quote = sat_quote.clone();
		msat_quote.unit = CurrencyUnit::Msat;
		msat_quote.amount = Some(CdkAmount::from(250_000));
		let msat_proofs = vec![dummy_proof(200_000, "m1"), dummy_proof(50_000, "m2")];
		let msat_event = mint_quote_received_event(&msat_quote, &msat_proofs).unwrap();
		assert_eq!(
			msat_event,
			Event::PaymentReceived {
				payment_id: PaymentId::Trusted(Cashu::id_to_32_byte_array("quote-sat-bolt11")),
				payment_hash: PaymentHash(payment_hash),
				amount_msat: 250_000,
				custom_records: vec![],
				lsp_fee_msats: None,
			}
		);

		// Reusable amountless BOLT12 offer quote: must not parse as BOLT11 and must emit exact
		// minted proof amount with distinct hashes per payment.
		let bolt12_quote = MintQuote {
			id: "quote-bolt12".to_string(),
			mint_url,
			payment_method: CdkPaymentMethod::BOLT12,
			amount: None,
			unit: CurrencyUnit::Msat,
			request: "lno1qgsqvgnwgcg35z6ee2h3yczraddm72xrfua9uve2rlrm9deu7xyfzrcgqgn3qzsyvfkx2myq"
				.to_string(),
			state: cdk::nuts::MintQuoteState::Paid,
			expiry: u64::MAX,
			secret_key: None,
			amount_issued: CdkAmount::ZERO,
			amount_paid: CdkAmount::ZERO,
			updated_at: 0,
			estimated_blocks: None,
			used_by_operation: None,
			version: 0,
		};
		let batch1 = vec![dummy_proof(12_345, "b12-1")];
		let batch2 = vec![dummy_proof(67_890, "b12-2")];
		let ev1 = mint_quote_received_event(&bolt12_quote, &batch1).unwrap();
		let ev2 = mint_quote_received_event(&bolt12_quote, &batch2).unwrap();
		match (ev1, ev2) {
			(
				Event::PaymentReceived { amount_msat: a1, payment_hash: h1, .. },
				Event::PaymentReceived { amount_msat: a2, payment_hash: h2, .. },
			) => {
				assert_eq!(a1, 12_345);
				assert_eq!(a2, 67_890);
				assert_ne!(h1, h2);
			},
			other => panic!("unexpected events: {other:?}"),
		}
	}

	#[cfg(feature = "_cashu-tests")]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn cashu_mpp_sizes_for_fee_reserve_and_fails_sync_on_insufficient_funds() {
		use crate::logging::LoggerType;
		use crate::{ChainSource, Network, StorageConfig, Tunables, WalletConfig};

		// Start a real local CDK mint with a non-zero fee reserve (5 sats) and MPP enabled.
		let mint_db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
		let backend = Arc::new(cdk_fake_wallet::FakeWallet::new(
			cdk::types::FeeReserve { min_fee_reserve: 5.into(), percent_fee_reserve: 0.0 },
			Default::default(),
			Default::default(),
			0,
			CurrencyUnit::Sat,
		));
		let mut builder = cdk::mint::MintBuilder::new(mint_db.clone());
		builder.configure_unit(CurrencyUnit::Sat, cdk::mint::UnitConfig::default()).unwrap();
		builder
			.add_payment_processor(
				CurrencyUnit::Sat,
				cdk::nuts::PaymentMethod::BOLT11,
				cdk::mint::MintMeltLimits::new(0, u64::MAX),
				backend.clone(),
			)
			.await
			.unwrap();
		let mint = Arc::new(builder.build_with_seed(mint_db, &[42; 64]).await.unwrap());
		mint.start().await.unwrap();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		let router =
			cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".into()]).await.unwrap();
		let server = tokio::spawn(async move {
			axum::serve(listener, router).await.unwrap();
		});

		let (path, store) = test_sqlite_store("mpp-fee-reserve");
		write_has_recovered(&store, true).await.unwrap();
		let logger = Arc::new(Logger::new(&LoggerType::LogFacade).unwrap());
		let tx_metadata = TxMetadataStore::new(Arc::clone(&store)).await;
		let event_queue = Arc::new(
			EventQueue::new(Arc::clone(&store), tx_metadata.clone(), Arc::clone(&logger))
				.await
				.unwrap(),
		);
		let runtime = Arc::new(Runtime::new(Arc::clone(&logger)).unwrap());
		let wallet_config = WalletConfig {
			storage_config: StorageConfig::LocalSQLite(path.to_string_lossy().into_owned()),
			logger_type: LoggerType::LogFacade,
			chain_source: ChainSource::Esplora {
				url: "http://127.0.0.1:1".to_string(),
				username: None,
				password: None,
			},
			lsp: (
				"127.0.0.1:9735".parse().unwrap(),
				ldk_node::bitcoin::secp256k1::PublicKey::from_secret_key(
					&Secp256k1::new(),
					&SecretKey::from_slice(&[5u8; 32]).unwrap(),
				),
				None,
			),
			scorer_url: None,
			rgs_url: None,
			network: Network::Regtest,
			seed: Seed::Seed64([9u8; 64]),
			tunables: Tunables::default(),
			extra_config: crate::ExtraConfig::Cashu(CashuConfig {
				mint_url: url.clone(),
				unit: CurrencyUnit::Sat,
				npubcash_url: None,
			}),
		};
		let cashu = Cashu::init(
			&wallet_config,
			CashuConfig { mint_url: url, unit: CurrencyUnit::Sat, npubcash_url: None },
			Arc::clone(&store),
			Arc::clone(&event_queue),
			tx_metadata,
			logger,
			Arc::clone(&runtime),
		)
		.await
		.unwrap();

		// Wait for mint info fetch to advertise NUT-15 MPP support.
		for _ in 0..50 {
			if cashu.supports_partial_payments() {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		assert!(cashu.supports_partial_payments());

		// Mint 100 sats into the Cashu wallet.
		let mint_quote = cashu
			.cashu_wallet
			.mint_quote(CdkPaymentMethod::BOLT11, Some(CdkAmount::from(100)), None, None)
			.await
			.unwrap();
		cashu.cashu_wallet.mint(&mint_quote.id, SplitTarget::default(), None).await.unwrap();
		assert_eq!(cashu.get_balance().await.unwrap(), Amount::from_sats(100).unwrap());

		// Create a 200-sat invoice to pay via MPP.
		let description = cdk_fake_wallet::FakeInvoiceDescription {
			pay_invoice_state: MeltQuoteState::Paid,
			check_payment_state: MeltQuoteState::Paid,
			pay_err: false,
			check_err: false,
		};
		let invoice_str = cdk_fake_wallet::create_fake_invoice(
			200_000,
			serde_json::to_string(&description).unwrap(),
		)
		.to_string();
		let invoice = Bolt11Invoice::from_str(&invoice_str).unwrap();

		// Calling pay_partial with full 100-sat balance (leaving 0 for the 5-sat fee reserve) MUST
		// fail synchronously with InsufficientFunds and MUST NOT emit Event::PaymentFailed.
		let err =
			cashu.pay_partial(invoice.clone(), Amount::from_sats(100).unwrap()).await.unwrap_err();
		assert!(
			matches!(err, TrustedError::InsufficientFunds),
			"expected InsufficientFunds, got {err:?}"
		);
		assert_eq!(event_queue.next_event().await, None);

		// max_partial_payment_amount must size downward by the 5-sat fee reserve (<= 95 sats).
		let affordable = cashu
			.max_partial_payment_amount(invoice.clone(), Amount::from_sats(100).unwrap())
			.await
			.unwrap();
		assert_eq!(affordable, Amount::from_sats(95).unwrap());

		// Two-phase prepare_pay_partial followed by cancel() must release reserved proofs and
		// emit no PaymentFailed event (simulating a synchronous LN dispatch failure).
		let prepared = cashu.prepare_pay_partial(invoice.clone(), affordable).await.unwrap();
		assert!(prepared.is_two_phase());
		prepared.cancel();
		// Allow the background task to finish cancelling the prepared melt.
		for _ in 0..50 {
			if cashu.get_balance().await.unwrap() == Amount::from_sats(100).unwrap() {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		assert_eq!(cashu.get_balance().await.unwrap(), Amount::from_sats(100).unwrap());
		assert_eq!(event_queue.next_event().await, None);

		// Two-phase prepare_pay_partial followed by confirm() settles against the mint and emits
		// PaymentSuccessful.
		let prepared = cashu.prepare_pay_partial(invoice.clone(), affordable).await.unwrap();
		let expected_id = PaymentId::Trusted(prepared.payment_id);
		prepared.confirm();
		let mut settled = None;
		for _ in 0..100 {
			if let Some(ev) = event_queue.next_event().await {
				settled = Some(ev);
				break;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		assert!(
			matches!(settled, Some(Event::PaymentSuccessful { payment_id, .. }) if payment_id == expected_id),
			"expected PaymentSuccessful for {expected_id:?}, got {settled:?}"
		);

		// Every MPP quote created must be tracked so Cashu::pay never reuses it.
		assert!(!cashu.mpp_quote_ids.read().unwrap().is_empty());

		cashu.stop().await;
		runtime.abort_cancellable_background_tasks();
		server.abort();
		let _ = server.await;
		mint.stop().await.unwrap();
		drop(cashu);
		drop(store);
		std::fs::remove_dir_all(path).unwrap();
	}
}
