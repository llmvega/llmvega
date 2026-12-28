"""Budgets per user, kept by the SDK itself: for an application that calls providers through the
built-in router and wants each of its users held to a spend.

    budgets = llmvega.BudgetManager()
    budgets.create_budget(total_budget=5.0, user="alice", duration="daily")
    router = llmvega.Router(model_list=[...], budget_manager=budgets)
    router.chat.completions.create(model="gpt", messages=[...], user="alice")

A router given a manager refuses a call for a ``user`` whose budget is spent
(:class:`BudgetExceededError`), and adds what each call cost to that user's spend. Spends reset
when their period ends. With ``path`` the budgets are kept in a JSON file, saved after each change.
The gateway's own budgets (``client.admin.budgets``) are the ones to use when calls go through it.
"""

from __future__ import annotations

import json
import os
import threading
import time
from typing import Any, Dict, List, Optional

__all__ = ["BudgetManager"]

_PERIODS = {"daily": 86_400, "weekly": 7 * 86_400, "monthly": 30 * 86_400, "yearly": 365 * 86_400}


class BudgetManager:
    def __init__(self, path: Optional[str] = None) -> None:
        self.path = path
        self._lock = threading.Lock()
        self._users: Dict[str, Dict[str, Any]] = {}
        if path and os.path.exists(path):
            with open(path, encoding="utf-8") as f:
                self._users = json.load(f)

    def _save(self) -> None:
        if self.path:
            tmp = f"{self.path}.tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump(self._users, f)
            os.replace(tmp, self.path)

    def create_budget(self, total_budget: float, user: str, duration: Optional[str] = None) -> Dict[str, Any]:
        """A budget of ``total_budget`` dollars for ``user``, renewed ``daily``, ``weekly``,
        ``monthly`` or ``yearly`` (or never, without ``duration``)."""
        if duration is not None and duration not in _PERIODS:
            raise ValueError(f"`duration` is one of {', '.join(_PERIODS)}")
        if total_budget < 0:
            raise ValueError("`total_budget` cannot be negative")
        with self._lock:
            entry = {"total_budget": float(total_budget), "current_cost": 0.0, "duration": duration,
                     "created_at": time.time(), "last_reset": time.time(), "model_cost": {}}
            self._users[user] = entry
            self._save()
            return dict(entry)

    def is_valid_user(self, user: str) -> bool:
        return user in self._users

    def get_users(self) -> List[str]:
        return list(self._users)

    def _reset_if_due(self, user: str) -> None:
        entry = self._users.get(user)
        if not entry or not entry.get("duration"):
            return
        if time.time() - entry["last_reset"] >= _PERIODS[entry["duration"]]:
            entry["current_cost"], entry["model_cost"], entry["last_reset"] = 0.0, {}, time.time()
            self._save()

    def get_total_budget(self, user: str) -> float:
        return float(self._users[user]["total_budget"])

    def get_current_cost(self, user: str) -> float:
        with self._lock:
            self._reset_if_due(user)
            return float(self._users.get(user, {}).get("current_cost", 0.0))

    def get_model_cost(self, user: str) -> Dict[str, float]:
        return dict(self._users.get(user, {}).get("model_cost", {}))

    def is_over(self, user: str) -> bool:
        """Whether ``user`` has a budget and has spent it."""
        return self.is_valid_user(user) and self.get_current_cost(user) >= self.get_total_budget(user)

    def projected_cost(self, user: str, cost: float) -> float:
        """What ``user`` will have spent after a call costing ``cost``."""
        return self.get_current_cost(user) + cost

    def update_cost(self, user: str, cost: float, model: Optional[str] = None) -> float:
        """Adds a call's cost to ``user``'s spend, answering the spend."""
        with self._lock:
            self._reset_if_due(user)
            entry = self._users.get(user)
            if entry is None:
                return 0.0
            entry["current_cost"] += float(cost)
            if model:
                entry["model_cost"][model] = entry["model_cost"].get(model, 0.0) + float(cost)
            self._save()
            return entry["current_cost"]

    def reset_cost(self, user: str) -> None:
        with self._lock:
            if user in self._users:
                self._users[user].update(current_cost=0.0, model_cost={}, last_reset=time.time())
                self._save()

    def delete_budget(self, user: str) -> None:
        with self._lock:
            self._users.pop(user, None)
            self._save()
