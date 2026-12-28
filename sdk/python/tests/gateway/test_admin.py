"""The management API through the client: objects made, changed only when unchanged since read,
paged through, and refused to those who may not."""

import uuid

import pytest

import llmvega

from .conftest import BASE_URL


def test_organizations_teams_and_keys(master):
    org = master.admin.organizations.create(name=f"Acme {uuid.uuid4().hex[:6]}")
    team = master.admin.teams.create(name="research", organization_id=org.id)
    made = master.admin.keys.create(name="research-key", team_id=team.id)
    assert made["key"].startswith("sk-") and made.team_id == team.id

    # Read, then changed only if unchanged since.
    k = master.admin.keys.get(made.id)
    etag = k.response_meta.etag
    assert etag
    master.admin.keys.update(made.id, if_match=etag, name="renamed")
    with pytest.raises(llmvega.PreconditionFailedError):
        master.admin.keys.update(made.id, if_match=etag, name="lost update")
    assert master.admin.keys.get(made.id).name == "renamed"

    # Paged through, a page at a time or all at once.
    for i in range(3):
        master.admin.keys.create(name=f"page-{i}", team_id=team.id)
    first = master.admin.keys.list(limit=2, team_id=team.id)
    assert len(first) == 2 and first.next_cursor
    everything = master.admin.keys.list_all(page_size=2, team_id=team.id)
    assert {k.name for k in everything} >= {"renamed", "page-0", "page-1", "page-2"}

    # A rotated key works and the old secret does not; a blocked key is refused.
    rotated = master.admin.keys.rotate(made.id)
    assert rotated["key"] != made["key"]
    with llmvega.Client(base_url=BASE_URL, api_key=rotated["key"], max_retries=0) as c:
        assert c.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "x"}]).text == "Echo: x"
        master.admin.keys.block(made.id)
        with pytest.raises((llmvega.AuthenticationError, llmvega.PermissionDeniedError)):
            c.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "x"}])
    master.admin.keys.unblock(made.id)
    master.admin.keys.delete(made.id)
    with pytest.raises(llmvega.NotFoundError):
        master.admin.keys.get(made.id)


def test_a_create_with_an_idempotency_key_is_made_once(master):
    ik = uuid.uuid4().hex
    a = master.admin.teams.create(name="once", idempotency_key=ik)
    b = master.admin.teams.create(name="once", idempotency_key=ik)
    assert a.id == b.id


def test_budgets_usage_and_any_other_resource(master, client, made_key):
    key_id = made_key.id
    budget = master.admin.budgets.create(name=f"b-{uuid.uuid4().hex[:6]}", max_budget="0.005")
    master.admin.budgets.assign(budget.id, entity_type="key", entity_id=key_id)
    assert len(master.admin.budgets.assignments(budget.id)) == 1

    # Spent past its budget, the key is refused, and not retried.
    retrying = client.with_options(max_retries=3)
    with pytest.raises(llmvega.BudgetExceededError):
        for _ in range(50):
            retrying.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "spend some money"}])

    rows = master.admin.usage.spend(group_by=["model_group"])
    assert any(r.get("model_group") == "gpt" for r in rows["data"])

    # Resources the SDK does not name, by their path.
    assert isinstance(master.admin.alert_rules.list().data, list)
    assert isinstance(master.admin.collection("rate_limits").list().data, list)
    assert master.admin.request("GET", "status")
    with pytest.raises(llmvega.PermissionDeniedError):
        client.admin.keys.list()
