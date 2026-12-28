"""The gateway's management API (``/admin/v1``): keys, organizations, teams, projects, users,
budgets, usage and every other resource it has.

Objects come back as :class:`AdminObject`, with every field the API gives. Lists come one page
at a time (:class:`Page`, with ``next_cursor``), or all at once with ``list_all``. A change can be
made only if nothing else changed the object first by passing ``if_match`` the ``etag`` its
``response_meta`` carries; a create can be made safe to retry with ``idempotency_key``.

Resources the SDK does not name are reached the same way by their path:
``client.admin.alert_rules.list()``, or ``client.admin.collection("alert_rules")``.
"""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
from typing import Any, Dict, List, Mapping, Optional, Sequence

from ._base import Req, clean, model, page, plain
from ._resources import Resource
from .types import AdminObject

PREFIX = "/admin/v1"


def _conditions(if_match: Optional[str], idempotency_key: Optional[str]) -> Dict[str, str]:
    h: Dict[str, str] = {}
    if if_match is not None:
        h["if-match"] = if_match
    if idempotency_key is not None:
        h["idempotency-key"] = idempotency_key
    return h


class Collection(Resource):
    """A management resource with the usual operations, at ``/admin/v1/<name>``."""

    def __init__(self, client: Any, name: str) -> None:
        super().__init__(client)
        self.path = f"{PREFIX}/{name.strip('/')}"

    def list(self, *, limit: Optional[int] = None, cursor: Optional[str] = None, **filters: Any) -> Any:
        """One page; ``next_cursor`` names the next."""
        params = clean(dict(filters, limit=limit, cursor=cursor))
        return self._call(Req("GET", self.path, params=params, cast=page(AdminObject)))

    def list_all(self, *, page_size: int = 100, **filters: Any) -> Any:
        """Every object, every page read."""
        if self._c._is_async:
            return self._alist_all(page_size, filters)
        out: List[Any] = []
        cursor = None
        while True:
            p = self.list(limit=page_size, cursor=cursor, **filters)
            out.extend(p.data)
            cursor = p.next_cursor
            if not cursor:
                return out

    async def _alist_all(self, page_size: int, filters: Dict[str, Any]) -> List[Any]:
        out: List[Any] = []
        cursor = None
        while True:
            p = await self.list(limit=page_size, cursor=cursor, **filters)
            out.extend(p.data)
            cursor = p.next_cursor
            if not cursor:
                return out

    def get(self, id: str) -> Any:
        return self._call(Req("GET", f"{self.path}/{id}", cast=model(AdminObject)))

    def create(self, *, idempotency_key: Optional[str] = None, **fields: Any) -> Any:
        return self._call(Req("POST", self.path, json=fields, headers=_conditions(None, idempotency_key),
                              cast=model(AdminObject)))

    def update(self, id: str, *, if_match: Optional[str] = None, **fields: Any) -> Any:
        """Changes the fields given (``PATCH``)."""
        return self._call(Req("PATCH", f"{self.path}/{id}", json=fields, headers=_conditions(if_match, None),
                              cast=model(AdminObject)))

    def replace(self, id: str, *, if_match: Optional[str] = None, **fields: Any) -> Any:
        """Replaces the object with the fields given (``PUT``)."""
        return self._call(Req("PUT", f"{self.path}/{id}", json=fields, headers=_conditions(if_match, None),
                              cast=model(AdminObject)))

    def delete(self, id: str, *, if_match: Optional[str] = None) -> Any:
        return self._call(Req("DELETE", f"{self.path}/{id}", headers=_conditions(if_match, None), cast=plain))

    def action(self, id: str, name: str, body: Optional[Mapping[str, Any]] = None) -> Any:
        """``POST /admin/v1/<name>/{id}:<action>``."""
        return self._call(Req("POST", f"{self.path}/{id}:{name}", json=dict(body or {}), cast=model(AdminObject)))


class Keys(Collection):
    def __init__(self, client: Any) -> None:
        super().__init__(client, "keys")

    def rotate(self, id: str, **body: Any) -> Any:
        """A new secret for the key; the response's ``key`` is the only time it is shown."""
        return self.action(id, "rotate", body)

    def block(self, id: str) -> Any:
        return self.action(id, "block")

    def unblock(self, id: str) -> Any:
        return self.action(id, "unblock")


class _WithMembers(Collection):
    def members(self, id: str) -> Any:
        return self._call(Req("GET", f"{self.path}/{id}/members", cast=page(AdminObject)))

    def add_member(self, id: str, user_id: str) -> Any:
        return self._call(Req("POST", f"{self.path}/{id}/members", json={"user_id": user_id}, cast=plain))

    def remove_member(self, id: str, user_id: str) -> Any:
        return self._call(Req("DELETE", f"{self.path}/{id}/members/{user_id}", cast=plain))


class Budgets(Collection):
    def __init__(self, client: Any) -> None:
        super().__init__(client, "budgets")

    def assign(self, id: str, *, entity_type: str, entity_id: str, **fields: Any) -> Any:
        """Applies the budget to a key, user, team, project, organization, customer or tag."""
        body = dict(fields, entity_type=entity_type, entity_id=entity_id)
        return self._call(Req("POST", f"{self.path}/{id}/assignments", json=body, cast=model(AdminObject)))

    def assignments(self, id: str) -> Any:
        return self._call(Req("GET", f"{self.path}/{id}/assignments", cast=page(AdminObject)))

    def unassign(self, assignment_id: str) -> Any:
        return self._call(Req("DELETE", f"{PREFIX}/budget_assignments/{assignment_id}", cast=plain))


class Usage(Resource):
    def query(self, *, metrics: Sequence[str] = ("spend",), group_by: Sequence[str] = (),
              from_: Optional[str] = None, to: Optional[str] = None, filters: Optional[Mapping[str, Any]] = None,
              granularity: Optional[str] = None, **extra: Any) -> Any:
        """``POST /admin/v1/usage:query``: metrics such as ``spend``, ``requests``, ``failures``,
        ``total_tokens`` or ``avg_latency_ms``, grouped by ``model_group``, ``team``, ``day`` and so on, over
        the days ``from_`` to ``to`` (``YYYY-MM-DD``; by default the last 30 days, UTC)."""
        today = datetime.now(timezone.utc).date()
        body = clean(dict(extra, metrics=list(metrics), group_by=list(group_by), filters=filters,
                          granularity=granularity, to=to or today.isoformat()))
        body["from"] = from_ or (today - timedelta(days=29)).isoformat()
        return self._call(Req("POST", f"{PREFIX}/usage:query", json=body, cast=plain))

    def spend(self, *, group_by: Sequence[str] = (), **kw: Any) -> Any:
        """What was spent, grouped as asked."""
        return self.query(metrics=("spend",), group_by=group_by, **kw)


class Requests(Resource):
    """The request log."""

    def list(self, **filters: Any) -> Any:
        return self._call(Req("GET", f"{PREFIX}/requests", params=clean(filters), cast=page(AdminObject)))

    def get(self, id: str) -> Any:
        return self._call(Req("GET", f"{PREFIX}/requests/{id}", cast=model(AdminObject)))


class Admin(Resource):
    def __init__(self, client: Any) -> None:
        super().__init__(client)
        self.keys = Keys(client)
        self.organizations = _WithMembers(client, "organizations")
        self.teams = _WithMembers(client, "teams")
        self.projects = Collection(client, "projects")
        self.users = Collection(client, "users")
        self.budgets = Budgets(client)
        self.usage = Usage(client)
        self.requests = Requests(client)
        self.prompts = Collection(client, "prompts")
        self.mcp_servers = Collection(client, "mcp_servers")
        self.search_tools = Collection(client, "search_tools")
        self.object_permissions = Collection(client, "object_permissions")

    def collection(self, name: str) -> Collection:
        """Any other management resource, by its path under ``/admin/v1``."""
        return Collection(self._c, name)

    def __getattr__(self, name: str) -> Collection:
        if name.startswith("_"):
            raise AttributeError(name)
        return Collection(self._c, name)

    def me(self) -> Any:
        """Who the key or session belongs to, and what it may do."""
        return self._call(Req("GET", f"{PREFIX}/me", cast=model(AdminObject)))

    def request(self, method: str, path: str, *, json: Any = None, params: Optional[Mapping[str, Any]] = None,
                headers: Optional[Mapping[str, str]] = None) -> Any:
        """Any management call, answering its JSON body. ``path`` is under ``/admin/v1``."""
        full = path if path.startswith("/") and path.startswith(PREFIX) else f"{PREFIX}/{path.lstrip('/')}"
        return self._call(Req(method.upper(), full, json=json, params=params, headers=dict(headers or {}), cast=plain))
