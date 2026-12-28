"""Callbacks: code of your own run around every call the built-in router makes.

A callback is a :class:`CustomLogger` (override the hooks you need) or a plain function. Give
them to one router (``Router(callbacks=[...])``) or to every router in the process
(``llmvega.callbacks.append(...)``, and ``success_callback`` / ``failure_callback`` for plain
functions). Hooks run in this order for each call:

1. ``log_pre_api_call(kwargs)``: before the call, with what it asks.
2. ``log_success_event(kwargs, response, start_time, end_time)`` or
   ``log_failure_event(kwargs, exception, start_time, end_time)``.
3. With the async router, also ``async_log_success_event`` / ``async_log_failure_event``.

A streamed answer's success is reported once, when the stream has been read to the end, with
the chunks put back together. A hook that raises is logged and never fails the call.
"""

from __future__ import annotations

import inspect
import logging
from typing import Any, Callable, List

__all__ = ["CustomLogger", "callbacks", "success_callback", "failure_callback", "registered"]

log = logging.getLogger("llmvega.hooks")


class CustomLogger:
    """Override the hooks you need; the others do nothing."""

    def log_pre_api_call(self, kwargs: dict) -> None:
        pass

    def log_success_event(self, kwargs: dict, response: Any, start_time: float, end_time: float) -> None:
        pass

    def log_failure_event(self, kwargs: dict, exception: BaseException, start_time: float, end_time: float) -> None:
        pass

    async def async_log_success_event(self, kwargs: dict, response: Any, start_time: float, end_time: float) -> None:
        pass

    async def async_log_failure_event(
        self, kwargs: dict, exception: BaseException, start_time: float, end_time: float
    ) -> None:
        pass


#: Loggers for every router in the process.
callbacks: List[CustomLogger] = []
#: Functions ``f(kwargs, response, start_time, end_time)`` called after every successful call.
success_callback: List[Callable[..., Any]] = []
#: Functions ``f(kwargs, exception, start_time, end_time)`` called after every failed call.
failure_callback: List[Callable[..., Any]] = []


class _Fn(CustomLogger):
    def __init__(self, on_success: Any = None, on_failure: Any = None) -> None:
        self.on_success, self.on_failure = on_success, on_failure

    def log_success_event(self, kwargs, response, start_time, end_time):
        if self.on_success is not None and not inspect.iscoroutinefunction(self.on_success):
            self.on_success(kwargs, response, start_time, end_time)

    def log_failure_event(self, kwargs, exception, start_time, end_time):
        if self.on_failure is not None and not inspect.iscoroutinefunction(self.on_failure):
            self.on_failure(kwargs, exception, start_time, end_time)

    async def async_log_success_event(self, kwargs, response, start_time, end_time):
        if self.on_success is not None and inspect.iscoroutinefunction(self.on_success):
            await self.on_success(kwargs, response, start_time, end_time)

    async def async_log_failure_event(self, kwargs, exception, start_time, end_time):
        if self.on_failure is not None and inspect.iscoroutinefunction(self.on_failure):
            await self.on_failure(kwargs, exception, start_time, end_time)


def _as_logger(c: Any) -> CustomLogger:
    return c if isinstance(c, CustomLogger) else _Fn(on_success=c)


def registered() -> List[CustomLogger]:
    """The process-wide callbacks, as loggers."""
    return (
        [_as_logger(c) for c in callbacks]
        + [_Fn(on_success=f) for f in success_callback]
        + [_Fn(on_failure=f) for f in failure_callback]
    )


def _each(loggers: List[Any], hook: str, *args: Any) -> None:
    for c in loggers:
        try:
            getattr(_as_logger(c), hook)(*args)
        except Exception:  # noqa: BLE001 - a callback never fails the call
            log.exception("callback %s failed", hook)


async def _aeach(loggers: List[Any], hook: str, *args: Any) -> None:
    for c in loggers:
        try:
            await getattr(_as_logger(c), hook)(*args)
        except Exception:  # noqa: BLE001
            log.exception("callback %s failed", hook)


def pre_call(loggers: List[Any], kwargs: dict) -> None:
    _each(loggers, "log_pre_api_call", kwargs)


def success(loggers: List[Any], kwargs: dict, response: Any, start: float, end: float) -> None:
    _each(loggers, "log_success_event", kwargs, response, start, end)


def failure(loggers: List[Any], kwargs: dict, error: BaseException, start: float, end: float) -> None:
    _each(loggers, "log_failure_event", kwargs, error, start, end)


async def async_success(loggers: List[Any], kwargs: dict, response: Any, start: float, end: float) -> None:
    await _aeach(loggers, "async_log_success_event", kwargs, response, start, end)


async def async_failure(loggers: List[Any], kwargs: dict, error: BaseException, start: float, end: float) -> None:
    await _aeach(loggers, "async_log_failure_event", kwargs, error, start, end)
