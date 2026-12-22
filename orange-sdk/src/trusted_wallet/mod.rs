//! This module defines the `TrustedWalletInterface` trait and its associated types.

use crate::store::TxStatus;

use ldk_node::lightning_invoice::Bolt11Invoice;

use bitcoin_payment_instructions::PaymentMethod;
use bitcoin_payment_instructions::amount::Amount;

use graduated_rebalancer::ReceivedLightningPayment;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "cashu")]
pub mod cashu;
#[cfg(feature = "_test-utils")]
pub mod dummy;
#[cfg(feature = "spark")]
pub mod spark;

/// Represents a payment with its associated details.
///
/// This struct contains information about a payment, including its unique ID,
/// amount, fee, status, and whether it is outbound or inbound.
#[derive(Debug, Clone)]
pub struct Payment {
	/// The unique identifier for the payment.
	pub id: [u8; 32],
	/// The amount of the payment.
	pub amount: Amount,
	/// The fee associated with the payment.
	pub fee: Amount,
	/// The current status of the payment (e.g., pending, completed, failed).
	pub status: TxStatus,
	/// Indicates whether the payment is outbound (`true`) or inbound (`false`).
	pub outbound: bool,
	/// The time the transaction was created
	pub time_since_epoch: Duration,
}

/// Handle to a prepared partial (MPP) payment on the trusted wallet.
///
/// For two-phase implementations (such as Cashu), funds are reserved synchronously during
/// preparation, and the actual payment is only submitted when [`Self::confirm`] is called. Calling
/// [`Self::cancel`] — or dropping the handle without confirming — releases the reservation without
/// dispatching an orphaned partial payment.
pub struct PreparedPartialPayment {
	/// The payment identifier for this trusted leg.
	pub payment_id: [u8; 32],
	commit_tx: Option<tokio::sync::oneshot::Sender<bool>>,
}

impl PreparedPartialPayment {
	/// Creates a two-phase handle whose execution is gated on `commit_tx`.
	#[cfg(feature = "cashu")]
	pub(crate) fn two_phase(
		payment_id: [u8; 32], commit_tx: tokio::sync::oneshot::Sender<bool>,
	) -> Self {
		Self { payment_id, commit_tx: Some(commit_tx) }
	}

	/// Creates a handle for an implementation that already dispatched the partial payment.
	#[cfg(feature = "_test-utils")]
	pub(crate) fn already_dispatched(payment_id: [u8; 32]) -> Self {
		Self { payment_id, commit_tx: None }
	}

	/// Returns `true` if cancelling this handle prevents the trusted leg from being sent.
	pub(crate) fn is_two_phase(&self) -> bool {
		self.commit_tx.is_some()
	}

	/// Commits the prepared partial payment so it proceeds to settlement.
	pub fn confirm(mut self) {
		if let Some(tx) = self.commit_tx.take() {
			let _ = tx.send(true);
		}
	}

	/// Cancels the prepared partial payment and releases reserved funds, if two-phase.
	pub fn cancel(mut self) {
		if let Some(tx) = self.commit_tx.take() {
			let _ = tx.send(false);
		}
	}
}

impl Drop for PreparedPartialPayment {
	fn drop(&mut self) {
		if let Some(tx) = self.commit_tx.take() {
			let _ = tx.send(false);
		}
	}
}

pub(crate) type DynTrustedWalletInterface = dyn TrustedWalletInterface + Send + Sync;

/// Represents a trait for a trusted wallet interface.
pub trait TrustedWalletInterface: Send + Sync + private::Sealed {
	/// Returns the current balance of the wallet.
	fn get_balance(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>>;

	/// Generates a new reusable address for receiving payments.
	/// Generally, this should be a BOLT 12 offer.
	fn get_reusable_receive_uri(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<String, TrustedError>> + Send + '_>>;

	/// Generates a Bolt11 invoice for the specified amount.
	fn get_bolt11_invoice(
		&self, amount: Option<Amount>,
	) -> Pin<Box<dyn Future<Output = Result<Bolt11Invoice, TrustedError>> + Send + '_>>;

	/// Lists all payments made through the wallet.
	fn list_payments(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Vec<Payment>, TrustedError>> + Send + '_>>;

	/// Estimates the fee for a payment to the given payment method with the specified amount.
	fn estimate_fee(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>>;

	/// Pays to the given payment method with the specified amount. This should not await
	/// the result of the payment, it should only initiate it and return the payment ID.
	///
	/// This should later emit a [`PaymentSuccessful`] or [`PaymentFailed`] event
	/// when the payment is completed or failed.
	///
	/// [`PaymentSuccessful`]: `crate::event::Event::PaymentSuccessful`
	/// [`PaymentFailed`]: `crate::event::Event::PaymentFailed`
	fn pay(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<[u8; 32], TrustedError>> + Send + '_>>;

	/// Returns whether this wallet supports making partial (multi-path) payments toward a
	/// BOLT 11 invoice.
	///
	/// When `true`, [`pay_partial`] may be used to pay only a portion of an invoice's amount,
	/// with the remainder paid out of another wallet (e.g. the self-custody lightning wallet)
	/// over the same payment hash.
	///
	/// [`pay_partial`]: Self::pay_partial
	fn supports_partial_payments(&self) -> bool;

	/// Estimates the maximum partial amount (up to `max_amount`) this wallet can pay toward
	/// `invoice` after reserving any required melt fees, routing fee reserves, and input fees.
	///
	/// Implementations that do not support partial payments should return
	/// [`TrustedError::UnsupportedOperation`].
	fn max_partial_payment_amount(
		&self, invoice: Bolt11Invoice, max_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<Amount, TrustedError>> + Send + '_>>;

	/// Prepares `partial_amount` toward `invoice` as a single part of a multi-path payment (MPP).
	///
	/// Two-phase implementations validate funds/fees and reserve proofs synchronously before
	/// returning a [`PreparedPartialPayment`], deferring actual network submission until
	/// [`PreparedPartialPayment::confirm`] is called so the caller can dispatch the sibling
	/// Lightning leg first and cancel cleanly if that dispatch fails.
	fn prepare_pay_partial(
		&self, invoice: Bolt11Invoice, partial_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<PreparedPartialPayment, TrustedError>> + Send + '_>>;

	/// Pays `partial_amount` toward the given BOLT 11 `invoice` as a single part of a
	/// multi-path payment (MPP).
	///
	/// The invoice's own amount is declared as the MPP total, so the remaining
	/// `invoice amount - partial_amount` is expected to be paid out of another wallet over the
	/// same payment hash for the receiver to claim the payment. This requires an amount-bearing
	/// invoice; paying toward a zero-amount invoice is not supported.
	///
	/// As with [`pay`], this only initiates the payment and returns its payment ID, later
	/// emitting a [`PaymentSuccessful`] or [`PaymentFailed`] event.
	///
	/// Implementations that do not support partial payments (see [`supports_partial_payments`])
	/// should return [`TrustedError::UnsupportedOperation`].
	///
	/// [`pay`]: Self::pay
	/// [`supports_partial_payments`]: Self::supports_partial_payments
	/// [`PaymentSuccessful`]: `crate::event::Event::PaymentSuccessful`
	/// [`PaymentFailed`]: `crate::event::Event::PaymentFailed`
	fn pay_partial(
		&self, invoice: Bolt11Invoice, partial_amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<[u8; 32], TrustedError>> + Send + '_>>;

	/// Waits for a payment with the given payment hash to succeed.
	/// Returns the `ReceivedLightningPayment` if successful, or `None` if it fails or times out.
	fn await_payment_success(
		&self, payment_hash: [u8; 32],
	) -> Pin<Box<dyn Future<Output = Option<ReceivedLightningPayment>> + Send + '_>>;

	/// Gets the lightning address for this wallet, if one is set.
	fn get_lightning_address(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Option<String>, TrustedError>> + Send + '_>>;

	/// Attempts to register the lightning address for this wallet.
	fn register_lightning_address(
		&self, name: String,
	) -> Pin<Box<dyn Future<Output = Result<(), TrustedError>> + Send + '_>>;

	/// Stops the wallet, cleaning up any resources.
	/// This is typically used to gracefully shut down the wallet.
	fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub(crate) struct WalletTrusted<T: TrustedWalletInterface + ?Sized>(pub(crate) Arc<Box<T>>);

impl<T: ?Sized + TrustedWalletInterface> graduated_rebalancer::TrustedWallet for WalletTrusted<T> {
	type Error = TrustedError;

	fn get_balance(
		&self,
	) -> Pin<Box<dyn Future<Output = Result<Amount, Self::Error>> + Send + '_>> {
		Box::pin(async move { self.0.get_balance().await })
	}

	fn get_bolt11_invoice(
		&self, amount: Option<Amount>,
	) -> Pin<Box<dyn Future<Output = Result<Bolt11Invoice, Self::Error>> + Send + '_>> {
		Box::pin(async move { self.0.get_bolt11_invoice(amount).await })
	}

	fn pay(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<[u8; 32], Self::Error>> + Send + '_>> {
		Box::pin(async move { self.0.pay(method, amount).await })
	}

	fn estimate_fee(
		&self, method: PaymentMethod, amount: Amount,
	) -> Pin<Box<dyn Future<Output = Result<Amount, Self::Error>> + Send + '_>> {
		Box::pin(async move { self.0.estimate_fee(method, amount).await })
	}

	fn await_payment_success(
		&self, payment_hash: [u8; 32],
	) -> Pin<Box<dyn Future<Output = Option<ReceivedLightningPayment>> + Send + '_>> {
		Box::pin(async move { self.0.await_payment_success(payment_hash).await })
	}
}

#[derive(Clone)]
/// Extra configuration needed for different types of wallets.
pub enum ExtraConfig {
	/// Configuration for Spark wallet.
	#[cfg(feature = "spark")]
	Spark(crate::SparkWalletConfig),
	/// Configuration for Cashu wallet.
	#[cfg(feature = "cashu")]
	Cashu(cashu::CashuConfig),
	/// Configuration for dummy wallet (test-only).
	#[cfg(feature = "_test-utils")]
	Dummy(dummy::DummyTrustedWalletExtraConfig),
}

/// Private module with a marker trait. This is to get around `private_bounds` errors while also
/// keeping the [`TrustedWalletInterface`] trait sealed. This is a common pattern in Rust to
/// prevent external code from implementing a trait. The `Sealed` trait is empty and is only used to
/// mark the types that are allowed to implement the [`TrustedWalletInterface`] trait.
mod private {
	pub trait Sealed {}

	// Only implement Sealed for types you want to allow
	#[cfg(feature = "spark")]
	impl Sealed for super::spark::Spark {}
	#[cfg(feature = "cashu")]
	impl Sealed for super::cashu::Cashu {}
	#[cfg(feature = "_test-utils")]
	impl Sealed for super::dummy::DummyTrustedWallet {}
}

/// An error type for the Spark wallet implementation.
#[derive(Debug)]
pub enum TrustedError {
	/// Not enough funds to complete the operation.
	InsufficientFunds,
	/// The wallet operation failed with a specific message.
	WalletOperationFailed(String),
	/// The provided network is invalid.
	InvalidNetwork,
	/// The spark wallet does not yet support the operation.
	UnsupportedOperation(String),
	/// Failed to convert an amount.
	AmountError,
	/// An I/O error occurred.
	IOError(ldk_node::lightning::io::Error),
	/// An unspecified error occurred.
	Other(String),
}

impl core::fmt::Display for TrustedError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
		write!(f, "{self:?}")
	}
}

impl From<ldk_node::lightning::io::Error> for TrustedError {
	fn from(e: ldk_node::lightning::io::Error) -> Self {
		TrustedError::IOError(e)
	}
}
