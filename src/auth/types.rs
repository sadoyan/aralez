use crate::auth::apikey::ApiKeyAuth;
use crate::auth::basic::BasicAuth;
use crate::auth::forward::ForwardAuth;
use crate::auth::jwt::JwtAuth;
use crate::utils::types::InnerAuth;
use pingora_proxy::Session;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
    Allowed,
    Denied,
    Responded,
}

#[async_trait::async_trait]
pub trait AuthValidator {
    async fn validate(&self, session: &mut Session) -> AuthOutcome;
}
pub async fn authenticate(auth: &InnerAuth, session: &mut Session) -> AuthOutcome {
    match &*auth.auth_type {
        "basic" => BasicAuth(&auth.auth_cred).validate(session).await,
        "apikey" => ApiKeyAuth(&auth.auth_cred).validate(session).await,
        "jwt" => JwtAuth().validate(session).await,
        "forward" => ForwardAuth(&auth.auth_cred).validate(session).await,
        _ => {
            log::warn!("Unsupported authentication mechanism : {}", &*auth.auth_type);
            AuthOutcome::Denied
        }
    }
}
