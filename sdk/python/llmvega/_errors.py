"""The errors the SDK raises: one class per kind of failure the gateway reports.

Every error carries what the gateway said about it (its ``code``, the ``provider`` that failed,
the parameter at fault) and what its response headers said (the call id, model group and
deployment), so a failure can be traced in the gateway's request log.
"""

from __future__ import annotations

from typing import Any, Dict, Optional

import httpx

__all__ = [
    "LLMVegaError",
    "APIError",
    "APIStatusError",
    "APIConnectionError",
    "APITimeoutError",
    "BadRequestError",
    "UnsupportedParamsError",
    "ContextWindowExceededError",
    "ContentPolicyViolationError",
    "AuthenticationError",
    "PermissionDeniedError",
    "NotFoundError",
    "ConflictError",
    "PreconditionFailedError",
    "UnprocessableEntityError",
    "RateLimitError",
    "BudgetExceededError",
    "InternalServerError",
    "BadGatewayError",
    "ServiceUnavailableError",
    "NoDeploymentsAvailableError",
]


class LLMVegaError(Exception):
    """The base of every error the SDK raises."""

    message: str

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


class APIError(LLMVegaError):
    """A call to the gateway that did not succeed."""

    def __init__(self, message: str, *, request: Optional[httpx.Request] = None) -> None:
        super().__init__(message)
        self.request = request


class APIConnectionError(APIError):
    """The gateway could not be reached, or a provider behind it could not be (HTTP 502)."""


class APITimeoutError(APIConnectionError):
    """The gateway, or the provider behind it, took too long."""


class APIStatusError(APIError):
    """The gateway answered with an error status."""

    status_code: int

    def __init__(
        self,
        message: str,
        *,
        response: Optional[httpx.Response] = None,
        body: Any = None,
        status_code: Optional[int] = None,
        headers: Optional[Dict[str, str]] = None,
    ) -> None:
        super().__init__(message, request=response.request if response is not None else None)
        self.response = response
        self.status_code = response.status_code if response is not None else (status_code or 500)
        self.body = body
        error = _error_object(body)
        self.code: Optional[str] = error.get("code")
        self.type: Optional[str] = error.get("type")
        self.param: Optional[str] = error.get("param")
        self.provider: Optional[str] = error.get("provider")
        h = response.headers if response is not None else httpx.Headers(headers or {})
        self.call_id: Optional[str] = h.get("x-llmvega-call-id")
        self.model_group: Optional[str] = h.get("x-llmvega-model-group")
        self.deployment_id: Optional[str] = h.get("x-llmvega-deployment-id")
        self.retry_after: Optional[float] = _retry_after(h)

    def __str__(self) -> str:
        code = f" ({self.code})" if self.code else ""
        return f"{self.status_code}{code}: {self.message}"


class BadRequestError(APIStatusError):
    pass


class UnsupportedParamsError(BadRequestError):
    pass


class ContextWindowExceededError(BadRequestError):
    pass


class ContentPolicyViolationError(BadRequestError):
    pass


class AuthenticationError(APIStatusError):
    pass


class PermissionDeniedError(APIStatusError):
    pass


class NotFoundError(APIStatusError):
    pass


class ConflictError(APIStatusError):
    pass


class PreconditionFailedError(APIStatusError):
    """A change made with ``if_match`` lost to another change made first."""


class UnprocessableEntityError(APIStatusError):
    pass


class RateLimitError(APIStatusError):
    pass


class BudgetExceededError(RateLimitError):
    """A budget is spent (HTTP 429, or 402 where the gateway is set to say so). Not retried."""


class InternalServerError(APIStatusError):
    pass


class BadGatewayError(InternalServerError):
    """The provider behind the gateway could not be reached or answered nonsense (HTTP 502)."""


class ServiceUnavailableError(InternalServerError):
    pass


class NoDeploymentsAvailableError(ServiceUnavailableError):
    pass


_BY_CODE: Dict[str, type] = {
    "bad_request": BadRequestError,
    "invalid_request": BadRequestError,
    "unsupported_params": UnsupportedParamsError,
    "context_window_exceeded": ContextWindowExceededError,
    "context_length_exceeded": ContextWindowExceededError,
    "content_policy_violation": ContentPolicyViolationError,
    "authentication_failed": AuthenticationError,
    "unauthenticated": AuthenticationError,
    "permission_denied": PermissionDeniedError,
    "not_found": NotFoundError,
    "conflict": ConflictError,
    "precondition_failed": PreconditionFailedError,
    "unprocessable_entity": UnprocessableEntityError,
    "rate_limited": RateLimitError,
    "budget_exceeded": BudgetExceededError,
    "api_connection_error": BadGatewayError,
    "service_unavailable": ServiceUnavailableError,
    "no_deployments_available": NoDeploymentsAvailableError,
    "internal_server_error": InternalServerError,
}

_BY_STATUS: Dict[int, type] = {
    400: BadRequestError,
    401: AuthenticationError,
    402: BudgetExceededError,
    403: PermissionDeniedError,
    404: NotFoundError,
    409: ConflictError,
    412: PreconditionFailedError,
    422: UnprocessableEntityError,
    429: RateLimitError,
    502: BadGatewayError,
    503: ServiceUnavailableError,
}


def _error_object(body: Any) -> Dict[str, Any]:
    """The error's fields, from the inference shape (``{"error": {...}}``) or a management
    problem document (``{"code", "detail", ...}``)."""
    if not isinstance(body, dict):
        return {}
    if isinstance(body.get("error"), dict):
        return body["error"]
    if "detail" in body or "title" in body:
        return {"code": body.get("code"), "type": body.get("type"), "message": body.get("detail") or body.get("title")}
    return {}


def _retry_after(headers: httpx.Headers) -> Optional[float]:
    value = headers.get("retry-after")
    if value is None:
        return None
    try:
        return max(0.0, float(value))
    except ValueError:
        return None


def error_for(response: httpx.Response) -> APIStatusError:
    """The error a failed response stands for, read from its body."""
    try:
        body: Any = response.json()
    except ValueError:
        body = response.text
    error = _error_object(body)
    message = error.get("message") or (body if isinstance(body, str) and body else response.reason_phrase)
    status = response.status_code
    if status == 408 or error.get("code") == "timeout":
        cls: type = _TimeoutStatusError
    elif status == 422 and error.get("code") == "invalid_request":
        cls = UnprocessableEntityError
    else:
        cls = _BY_CODE.get(error.get("code") or "") or _BY_STATUS.get(status) or (
            InternalServerError if status >= 500 else APIStatusError
        )
    return cls(str(message), response=response, body=body)


class _TimeoutStatusError(APIStatusError, APITimeoutError):
    """A timeout the gateway reported (HTTP 408): both a status error and a timeout."""


def error_from_core(exc: BaseException) -> LLMVegaError:
    """The SDK error for a failure the built-in core raised (``_core.CoreError``)."""
    args = list(exc.args) + [None] * 9
    code, message, status, provider, model, param, model_group, deployment_id, retry_after = args[:9]
    body = {"error": {"message": message, "code": code, "param": param, "provider": provider, "model": model}}
    headers = {}
    if model_group:
        headers["x-llmvega-model-group"] = model_group
    if deployment_id:
        headers["x-llmvega-deployment-id"] = deployment_id
    if retry_after is not None:
        headers["retry-after"] = str(retry_after)
    status = int(status or 500)
    if code == "timeout":
        cls: type = _TimeoutStatusError
    else:
        cls = _BY_CODE.get(code or "") or _BY_STATUS.get(status) or (InternalServerError if status >= 500 else APIStatusError)
    return cls(str(message), body=body, status_code=status, headers=headers)
