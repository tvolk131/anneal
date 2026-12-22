//! A deployed v1 consumer. Its bindings come from the released schema only, so
//! it sees exactly what an old client sees when the current producer changes.
include!("../generated/bindings.rs");

use contracts::orders::v1::{order_service_server::OrderService, GetOrderRequest, Order, Status};
use tonic::{Request, Response};

pub struct V1Service;

#[tonic::async_trait]
impl OrderService for V1Service {
    async fn get_order(
        &self,
        request: Request<GetOrderRequest>,
    ) -> Result<Response<Order>, tonic::Status> {
        Ok(Response::new(Order {
            id: request.into_inner().id,
            amount_cents: 1999,
            skus: vec!["sku-a".into(), "sku-b".into()],
            status: Status::Paid as i32,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::orders::v1::{
        order_service_client::OrderServiceClient, order_service_server::OrderServiceServer,
    };
    use prost::Message;

    /// Bytes written by the current Python producer must decode to the
    /// released v1 meaning: same values under the same field numbers.
    #[test]
    fn v1_consumer_decodes_current_producer_bytes() {
        let bytes = include_bytes!("../samples/current.bin");
        let order = Order::decode(&bytes[..]).expect("v1 consumer must decode current bytes");
        assert_eq!(order.id, "ord-42");
        assert_eq!(order.amount_cents, 1999);
        assert_eq!(order.skus, vec!["sku-a".to_string(), "sku-b".to_string()]);
        assert_eq!(order.status, Status::Paid as i32);
    }

    /// Generated v1 Tonic client and server agree in process (no socket).
    #[tokio::test]
    async fn v1_generated_service_round_trip() {
        let mut client = OrderServiceClient::new(OrderServiceServer::new(V1Service));
        let reply = client
            .get_order(GetOrderRequest { id: "ord-42".into() })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reply.amount_cents, 1999);
    }
}
