//! Register one catalog route as one actix resource.

use actix_web::{FromRequest, Handler, Responder, web};
use irys_api_routes::{Method, Route};

pub fn register<R: Route>(route: R) -> Registration<R> {
    Registration {
        route,
        resource: web::resource(route.template()),
        registered: Vec::new(),
    }
}

#[must_use = "the route is not served until finish returns its resource"]
pub struct Registration<R> {
    route: R,
    resource: actix_web::Resource,
    registered: Vec<Method>,
}

impl<R: Route> Registration<R> {
    pub fn on<F, Args>(self, method: Method, handler: F) -> Self
    where
        F: Handler<Args> + Clone,
        Args: FromRequest + 'static,
        F::Output: Responder + 'static,
    {
        let registration = if method == Method::Get
            && self.route.methods().contains(&Method::Head)
            && !self.registered.contains(&Method::Head)
        {
            self.attach(Method::Head, handler.clone())
        } else {
            self
        };
        registration.attach(method, handler)
    }

    fn attach<F, Args>(mut self, method: Method, handler: F) -> Self
    where
        F: Handler<Args>,
        Args: FromRequest + 'static,
        F::Output: Responder + 'static,
    {
        assert!(
            !self.registered.contains(&method),
            "{:?} ({}): {method} has two handlers",
            self.route,
            self.route.template()
        );
        self.resource = self
            .resource
            .route(web::method(actix_method(method)).to(handler));
        self.registered.push(method);
        self
    }

    pub fn app_data<U: 'static>(mut self, data: U) -> Self {
        self.resource = self.resource.app_data(data);
        self
    }

    pub fn finish(self) -> actix_web::Resource {
        let declared = self.route.methods();
        let missing: Vec<_> = declared
            .iter()
            .copied()
            .filter(|method| !self.registered.contains(method))
            .collect();
        let undeclared: Vec<_> = self
            .registered
            .iter()
            .copied()
            .filter(|method| !declared.contains(method))
            .collect();
        assert!(
            missing.is_empty() && undeclared.is_empty(),
            "{:?} ({}) does not serve the methods the route catalog declares: missing {missing:?}, not declared {undeclared:?}",
            self.route,
            self.route.template()
        );
        self.resource
    }
}

fn actix_method(method: Method) -> actix_web::http::Method {
    match method {
        Method::Get => actix_web::http::Method::GET,
        Method::Head => actix_web::http::Method::HEAD,
        Method::Post => actix_web::http::Method::POST,
        Method::Put => actix_web::http::Method::PUT,
        Method::Delete => actix_web::http::Method::DELETE,
        Method::Patch => actix_web::http::Method::PATCH,
    }
}

#[cfg(test)]
mod tests {
    use actix_web::http::{StatusCode, header::ALLOW};
    use actix_web::{App, HttpResponse, test as actix_test};
    use irys_api_routes::PublicRoute;

    use super::*;

    async fn ok() -> HttpResponse {
        HttpResponse::Ok().body("abcdef")
    }

    async fn no_content() -> HttpResponse {
        HttpResponse::NoContent().finish()
    }

    #[actix_web::test]
    async fn get_also_serves_head_and_wrong_method_is_405() {
        let resource = register(PublicRoute::Info).on(Method::Get, ok).finish();
        let app = actix_test::init_service(App::new().service(resource)).await;
        let head = actix_test::call_service(
            &app,
            actix_test::TestRequest::default()
                .method(actix_web::http::Method::HEAD)
                .uri(PublicRoute::Info.template())
                .to_request(),
        )
        .await;
        assert_eq!(head.status(), StatusCode::OK);

        let post = actix_test::call_service(
            &app,
            actix_test::TestRequest::post()
                .uri(PublicRoute::Info.template())
                .to_request(),
        )
        .await;
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allow = post.headers().get(ALLOW).expect("Allow").to_str().unwrap();
        assert!(
            allow.contains("GET") && allow.contains("HEAD"),
            "Allow: {allow}"
        );
    }

    #[actix_web::test]
    async fn explicit_head_handler_is_kept() {
        let resource = register(PublicRoute::Info)
            .on(Method::Head, no_content)
            .on(Method::Get, ok)
            .finish();
        let app = actix_test::init_service(App::new().service(resource)).await;
        let head = actix_test::call_service(
            &app,
            actix_test::TestRequest::default()
                .method(actix_web::http::Method::HEAD)
                .uri(PublicRoute::Info.template())
                .to_request(),
        )
        .await;
        assert_eq!(head.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    #[should_panic(expected = "missing [Post]")]
    fn missing_catalog_method_panics() {
        let _ = register(PublicRoute::ExecutionRpc).finish();
    }

    #[test]
    #[should_panic(expected = "not declared [Get]")]
    fn undeclared_method_panics() {
        let _ = register(PublicRoute::ExecutionRpc)
            .on(Method::Post, ok)
            .on(Method::Get, ok)
            .finish();
    }
}
