include!("../generated/bindings.rs");

use common::Person;
use greeting::{greeter_server::Greeter, Greeting};
use tonic::{Request, Response, Status};

pub struct GreetingService;

#[tonic::async_trait]
impl Greeter for GreetingService {
    async fn greet(&self, request: Request<Person>) -> Result<Response<Greeting>, Status> {
        let name = request.into_inner().name;
        Ok(Response::new(Greeting {
            message: format!("Hello, {name}!"),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use greeting::{greeter_client::GreeterClient, greeter_server::GreeterServer};

    #[tokio::test]
    async fn greets_an_imported_person_over_grpc() {
        // The generated server is a Tower service. Call it directly to exercise
        // gRPC routing, framing and both Prost codecs without opening a socket.
        let server = GreeterServer::new(GreetingService);
        let mut client = GreeterClient::new(server);
        let response = client.greet(Person { name: "Ada".into() }).await.unwrap();
        assert_eq!(response.into_inner().message, "Hello, Ada!");
    }
}
