# The dashboard

The dashboard is where people manage the gateway in a browser: keys, people and teams, models,
spend, the request log and the settings. It is a separate server, which serves its pages and passes
`/admin/v1` and `/auth` through to the gateway, so it can do nothing the management API would not
let the person signed in do.

## Running it

The [Compose stack](../deploy/compose/docker-compose.prod.yml) and the
[Helm chart](../deploy/helm/llmvega/README.md) run it beside the gateway, on port 3000. On its own:

```sh
docker build -f dashboard/Dockerfile -t llmvega-dashboard .
docker run -p 3000:3000 -e LLMVEGA_API_URL=http://gateway:4000 llmvega-dashboard
```

`LLMVEGA_API_URL` is where it finds the gateway. `LLMVEGA_TRUSTED_PROXIES` names load balancers in
front of it whose `x-forwarded-for` it believes, and the gateway's `server.trusted_proxies` must
name the dashboard for the gateway to believe the browser addresses it passes on. Set
`server.public_url` on the gateway to the dashboard's address, so the links in invitations and
password emails lead to it. From the repository, `cd dashboard && npm ci && npm run dev` runs it
against a gateway on `localhost:4000`.

## Signing in

The first person is the owner, made with `llmvega setup owner --email you@example.com`
([getting started](getting-started.md#7-an-owner-for-the-dashboard)). Everyone else is invited from
the Users page. With `email` set in the configuration the invitation is emailed; without it, the
dashboard shows the link to pass on. An invitation's link sets the person's password, and
Forgot password sends a new one by email.

Single sign-on with OpenID Connect is set up in `auth.oidc`, or on the Settings page. A provider's
groups can give roles and team memberships (`role_mappings`, `team_mappings`), people can be made
on first sign-in (`auto_provision`), and `allowed_email_domains` limits who may. With
`auth.disable_password_login`, once a provider is set up nobody signs in with a password.

A session ends after `auth.session.idle_secs` without use (8 hours) and `auth.session.absolute_secs`
after signing in (7 days). Cookies are `Secure`, so the dashboard needs HTTPS; only for local
development over plain HTTP, set `auth.session.secure_cookie: false`.

## What each person sees

What a person may do comes from their roles ([concepts](concepts.md#who-is-asking)): Owner, Admin,
Developer, Viewer, or a custom role. The menu shows only the pages their permissions open, and
pages show only the actions they may take. A team's admin manages that team, its projects and keys,
and nothing outside it. Every change made in the dashboard is in the Audit log, under the name of
whoever made it.

## The pages

**Access**

- **Keys**: the keys applications use, with their models, budgets, limits and expiry; make, change,
  rotate or revoke one.
- **Users**, **Teams**, **Projects** and **Organizations**: who signs in, and the groups whose keys,
  models, budgets and limits are managed together.
- **Customers**: your own end users, as callers name them on each request, with the models and
  regions each may use.

**Models**

- **Models**: model groups and the deployments behind them, from the configuration file and added
  here, with a test for each deployment.
- **Credentials**: provider credentials with a name, shared by the models added here; change one
  and every model using it follows.
- **Model hub**: every model the gateway offers, with what it can do and what it costs.
- **Access groups**: models and MCP servers given one name, so they can be allowed, budgeted and
  limited together.
- **Playground**: call models with a key, as a client would, several side by side.
- **Request debugger**: what each provider would be sent for a request. Nothing is sent.

**Tools & data**

- **MCP servers**, **Search tools**, **Prompts** and **Vector stores**: the tool servers callers
  reach at `/mcp`, the web search services at `/v1/search/<name>`, prompt templates with their
  versions, and the vector stores callers have made.

**Usage & Cost**

- **Usage**: spend, requests and tokens by day, for any key, person, team, model, customer or tag.
- **Budgets** and **Rate limits**: spending limits and speed limits, each with what it is using now.
- **Tags**: the names requests carry to count their spend apart.

**Requests**

- **Request log**: every request, newest first, searchable, with who sent it, what answered, what
  it cost and how long it took; a call id opens one.
- **Log destinations**: where finished requests are sent: webhooks, OpenTelemetry, S3, Azure
  storage, Langfuse, LangSmith or Datadog.
- **Audit log**: every change, by whom, when and what it changed.
- **Health**: the gateway, its database and Redis, each instance (with Drain and Resume), and each
  deployment's state.

**Safety**

- **Guardrails** and **Policies**: checks on what goes to models and what they answer, and the sets
  of them that apply where, kept as versions.

**Platform**

- **Routing**: how deployments are chosen, retried, cooled down and fallen back from; changes apply
  on every instance without a restart.
- **Caching**: what answers are kept, for whom, and what that has saved.
- **Alerts**: who is emailed or messaged when budgets run out, deployments fail or requests slow.
- **Settings**: the dashboard's look, sign-in, group and token mappings, prices, mail, and the
  configuration the gateway runs with, secrets hidden.

Anyone signed in can change their own password from the menu under their name.
