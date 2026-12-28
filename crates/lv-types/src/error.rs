use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

/// Every failure in LLMVega is classified into one of these kinds. The kind decides the HTTP
/// status returned to clients, whether the router retries, and which fallback list applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    BadRequest,
    UnsupportedParams,
    Authentication,
    PermissionDenied,
    NotFound,
    ContextWindowExceeded,
    ContentPolicyViolation,
    UnprocessableEntity,
    RateLimit,
    BudgetExceeded,
    /// The same, for a gateway configured to answer 402 instead of 429.
    BudgetExceededPayment,
    Timeout,
    ApiConnection,
    ServiceUnavailable,
    InternalServer,
    NoDeploymentsAvailable,
}

/// Which fallback list the router turns to when a model group fails with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallbacks {
    /// None: another model would fail the same way.
    None,
    /// `routing.fallbacks` (or the request's own, or `routing.default_fallbacks`).
    Generic,
    /// `routing.context_window_fallbacks`, else the generic list.
    ContextWindow,
    /// `routing.content_policy_fallbacks`, else the generic list.
    ContentPolicy,
}

impl ErrorKind {
    /// Every kind, in the order the error reference lists them.
    pub const ALL: [ErrorKind; 16] = {
        use ErrorKind::*;
        [
            BadRequest,
            UnsupportedParams,
            Authentication,
            PermissionDenied,
            NotFound,
            ContextWindowExceeded,
            ContentPolicyViolation,
            UnprocessableEntity,
            RateLimit,
            BudgetExceeded,
            BudgetExceededPayment,
            Timeout,
            ApiConnection,
            ServiceUnavailable,
            InternalServer,
            NoDeploymentsAvailable,
        ]
    };

    /// The fallback list for this kind. A caller out of budget gets none; the router makes an
    /// exception for deployments that are out of budget.
    pub fn fallbacks(self) -> Fallbacks {
        use ErrorKind::*;
        match self {
            BadRequest | UnsupportedParams | UnprocessableEntity | BudgetExceeded | BudgetExceededPayment => {
                Fallbacks::None
            }
            ContextWindowExceeded => Fallbacks::ContextWindow,
            ContentPolicyViolation => Fallbacks::ContentPolicy,
            _ => Fallbacks::Generic,
        }
    }

    /// What the error means and what to do about it, for the error reference.
    pub fn explanation(self) -> &'static str {
        use ErrorKind::*;
        match self {
            BadRequest => {
                "The request is malformed or names a parameter or value the gateway or the provider refuses. \
                 The message says which; `param` names the field when it is known. Fix the request; retrying \
                 it unchanged fails the same way."
            }
            UnsupportedParams => {
                "The deployment's provider cannot do what the request asks: an endpoint it does not serve \
                 (batches, a native Anthropic or OpenAI path) or an option it has no equivalent for. \
                 Use a model group whose provider supports it. Parameters that only change the output's \
                 details are translated per provider rather than refused."
            }
            Authentication => {
                "The key in `Authorization` (or `x-api-key`, `x-goog-api-key`) is missing, unknown, expired or \
                 revoked. From a provider, the deployment's own key was refused: the deployment is cooled \
                 down and another one is tried."
            }
            PermissionDenied => {
                "The key is valid but may not do this: the model is not in its allow-list, the end user or \
                 the client's address is blocked, or a role lacks the permission. An administrator can \
                 widen the key, team or role."
            }
            NotFound => {
                "No such model group, file, batch, response or other object, or one that belongs to another \
                 team. Model names are the `model_groups` names (or aliases), not provider model names."
            }
            ContextWindowExceeded => {
                "The prompt does not fit the model's context window. Deployments whose `max_input_tokens` is \
                 too small are skipped before calling them. Shorten the prompt, or set \
                 `routing.context_window_fallbacks` to a group with a larger window."
            }
            ContentPolicyViolation => {
                "A guardrail blocked the request or the reply, or the provider refused it for its content. \
                 The message names the guardrail and why. `routing.content_policy_fallbacks` can send the \
                 request to another group when a provider refuses it."
            }
            UnprocessableEntity => {
                "The request is well formed but cannot be processed, for instance when a plugin refuses it. \
                 The message says why."
            }
            RateLimit => {
                "A rate limit was reached: requests or tokens a minute, or tokens a day, set on the key, \
                 its user, team or another scope, or the provider's own limit. `Retry-After` says when to try again. A provider's limit \
                 is retried and other deployments are tried first."
            }
            BudgetExceeded => {
                "A budget is used up: the key's, user's, team's, project's, organization's, customer's or a \
                 tag's. Another model would not help, so there is no fallback. When every deployment of a group is \
                 out of its own budget, the fallbacks are tried. Raise the budget or wait for it to reset."
            }
            BudgetExceededPayment => {
                "The same as `budget_exceeded`, answered with 402 because `budgets.exceeded_status` is 402."
            }
            Timeout => {
                "The provider did not answer in time: the deployment's `timeout_ms` (or `routing.timeout_ms`), \
                 `stream_timeout_ms` for a stream gone quiet, or `routing.total_timeout_ms` for the whole \
                 request. Retried, then other deployments and fallbacks are tried."
            }
            ApiConnection => {
                "The gateway could not reach the provider: DNS, TLS or a refused or dropped connection. \
                 Retried on other deployments. If it persists, check the deployment's `api_base` and the \
                 network path to the provider."
            }
            ServiceUnavailable => {
                "The provider is overloaded or down (502, 503, 529): retried, then other deployments and \
                 fallbacks are tried. From the gateway itself: it is at capacity, or the database or Redis \
                 it needs to check keys and budgets cannot be reached; `/readyz` and its logs say which."
            }
            InternalServer => {
                "The provider failed (500), or the gateway did. Retried. If the gateway's own logs show an \
                 error with the response's `x-llmvega-call-id`, please report it."
            }
            NoDeploymentsAvailable => {
                "No deployment of the group can take the request: they are cooling down after failures, \
                 or none matches the request's tags, or a routing plugin chose none of them. When they are \
                 cooling down, `Retry-After` says when the first cooldown ends. The cooldown and health \
                 metrics show which deployments and why."
            }
        }
    }

    pub fn http_status(self) -> u16 {
        use ErrorKind::*;
        match self {
            BadRequest | UnsupportedParams | ContextWindowExceeded | ContentPolicyViolation => 400,
            Authentication => 401,
            PermissionDenied => 403,
            NotFound => 404,
            Timeout => 408,
            UnprocessableEntity => 422,
            RateLimit | BudgetExceeded => 429,
            BudgetExceededPayment => 402,
            InternalServer => 500,
            ApiConnection => 502,
            ServiceUnavailable | NoDeploymentsAvailable => 503,
        }
    }

    /// The `error.type` value used in OpenAI-format error bodies.
    pub fn openai_type(self) -> &'static str {
        use ErrorKind::*;
        match self {
            BadRequest
            | UnsupportedParams
            | ContextWindowExceeded
            | ContentPolicyViolation
            | UnprocessableEntity
            | NotFound => "invalid_request_error",
            Authentication => "authentication_error",
            PermissionDenied => "permission_error",
            RateLimit | BudgetExceeded | BudgetExceededPayment => "rate_limit_error",
            Timeout => "timeout_error",
            ApiConnection => "api_connection_error",
            ServiceUnavailable | NoDeploymentsAvailable => "service_unavailable_error",
            InternalServer => "server_error",
        }
    }

    /// Stable machine-readable code (`error.code`).
    pub fn code(self) -> &'static str {
        use ErrorKind::*;
        match self {
            BadRequest => "bad_request",
            UnsupportedParams => "unsupported_params",
            Authentication => "authentication_failed",
            PermissionDenied => "permission_denied",
            NotFound => "not_found",
            ContextWindowExceeded => "context_window_exceeded",
            ContentPolicyViolation => "content_policy_violation",
            UnprocessableEntity => "unprocessable_entity",
            RateLimit => "rate_limited",
            BudgetExceeded | BudgetExceededPayment => "budget_exceeded",
            Timeout => "timeout",
            ApiConnection => "api_connection_error",
            ServiceUnavailable => "service_unavailable",
            InternalServer => "internal_server_error",
            NoDeploymentsAvailable => "no_deployments_available",
        }
    }

    /// Parses a stable code (`rate_limited`, `timeout`, …) or the snake_case kind name.
    pub fn from_code(code: &str) -> Option<Self> {
        use ErrorKind::*;
        const ALL: [ErrorKind; 15] = [
            BadRequest,
            UnsupportedParams,
            Authentication,
            PermissionDenied,
            NotFound,
            ContextWindowExceeded,
            ContentPolicyViolation,
            UnprocessableEntity,
            RateLimit,
            BudgetExceeded,
            Timeout,
            ApiConnection,
            ServiceUnavailable,
            InternalServer,
            NoDeploymentsAvailable,
        ];
        ALL.into_iter().find(|k| {
            k.code() == code
                || serde_json::to_value(k).ok().and_then(|v| v.as_str().map(|s| s == code)).unwrap_or(false)
        })
    }

    /// Transient failures worth retrying, possibly on the same deployment.
    pub fn is_retryable(self) -> bool {
        use ErrorKind::*;
        matches!(self, RateLimit | Timeout | ApiConnection | ServiceUnavailable | InternalServer)
    }

    /// Failures caused by the deployment rather than the request: another deployment of the same
    /// model group may succeed, and the failing deployment counts towards its cooldown.
    pub fn is_deployment_fault(self) -> bool {
        use ErrorKind::*;
        self.is_retryable() || matches!(self, Authentication | PermissionDenied | NotFound)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{}: {message}", kind.code())]
pub struct LvError {
    pub kind: ErrorKind,
    pub message: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub param: Option<Box<str>>,
    /// HTTP status returned by the upstream provider, if the error came from one.
    pub upstream_status: Option<u16>,
    /// Minimum wait suggested by the upstream (`Retry-After`).
    pub retry_after: Option<Duration>,
    /// Which deployments it had reached, once it has been routed.
    pub origin: Option<Box<ErrorOrigin>>,
}

/// How far a request got before failing, for recording it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorOrigin {
    pub model_group: String,
    pub deployment_id: String,
    pub attempts: u32,
    pub fallbacks: Vec<String>,
}

impl LvError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            provider: None,
            model: None,
            param: None,
            upstream_status: None,
            retry_after: None,
            origin: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::BadRequest, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InternalServer, message)
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_param(mut self, param: impl Into<String>) -> Self {
        self.param = Some(param.into().into_boxed_str());
        self
    }

    pub fn with_upstream_status(mut self, status: u16) -> Self {
        self.upstream_status = Some(status);
        self
    }

    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    pub fn status(&self) -> u16 {
        self.kind.http_status()
    }

    /// OpenAI-format error body: `{"error": {"message", "type", "param", "code"}}`.
    pub fn to_openai_body(&self) -> Value {
        json!({
            "error": {
                "message": self.message,
                "type": self.kind.openai_type(),
                "param": self.param,
                "code": self.kind.code(),
                "provider": self.provider,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_retry_classification() {
        assert_eq!(ErrorKind::RateLimit.http_status(), 429);
        assert_eq!(ErrorKind::BudgetExceeded.http_status(), 429);
        assert_eq!(ErrorKind::ContextWindowExceeded.http_status(), 400);
        assert!(ErrorKind::ServiceUnavailable.is_retryable());
        assert!(!ErrorKind::BadRequest.is_retryable());
        assert!(ErrorKind::Authentication.is_deployment_fault());
        assert!(!ErrorKind::ContextWindowExceeded.is_deployment_fault());
    }

    #[test]
    fn parses_codes_and_kind_names() {
        assert_eq!(ErrorKind::from_code("rate_limited"), Some(ErrorKind::RateLimit));
        assert_eq!(ErrorKind::from_code("rate_limit"), Some(ErrorKind::RateLimit));
        assert_eq!(ErrorKind::from_code("timeout"), Some(ErrorKind::Timeout));
        assert_eq!(ErrorKind::from_code("nope"), None);
    }

    #[test]
    fn openai_body_shape() {
        let body =
            LvError::new(ErrorKind::ContextWindowExceeded, "too long").with_provider("anthropic").to_openai_body();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "context_window_exceeded");
        assert_eq!(body["error"]["message"], "too long");
        assert_eq!(body["error"]["provider"], "anthropic");
    }
}
