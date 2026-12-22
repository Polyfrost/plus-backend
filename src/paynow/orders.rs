use super::{
	PayNowClient, PayNowError,
	models::{Order, Refund},
};

impl PayNowClient {
	pub(crate) async fn order(&self, order_id: &str) -> Result<Order, PayNowError> {
		self.get(&format!("/orders/{order_id}")).await
	}

	pub(crate) async fn order_refunds(
		&self,
		order_id: &str,
	) -> Result<Vec<Refund>, PayNowError> {
		self.get(&format!("/orders/{order_id}/refunds")).await
	}
}
