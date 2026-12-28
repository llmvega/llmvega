# The module, applied against mocked providers: nothing is created in Google Cloud. Run with
#   terraform init -backend=false && terraform test

mock_provider "google" {
  mock_data "google_project" {
    defaults = { number = "123456789012" }
  }
  mock_resource "google_sql_database_instance" {
    defaults = { private_ip_address = "10.30.0.5", connection_name = "p:europe-west2:llmvega-db" }
  }
  mock_resource "google_redis_instance" {
    defaults = { host = "10.30.1.4", port = 6379, auth_string = "mock-redis-auth-string" }
  }
  mock_resource "google_service_account" {
    defaults = { email = "llmvega-gateway@p.iam.gserviceaccount.com", member = "serviceAccount:llmvega-gateway@p.iam.gserviceaccount.com" }
  }
  mock_resource "google_storage_bucket_object" {
    defaults = { md5hash = "bW9jaw==" }
  }
  mock_resource "google_cloud_run_v2_service" {
    defaults = { uri = "https://llmvega-gateway-123456789012.europe-west2.run.app" }
  }
}

mock_provider "random" {
  mock_resource "random_password" {
    defaults = { result = "Mock0Password0That0Is0Long0Enough0For0Every0Rule" }
  }
}

variables {
  project_id      = "p"
  region          = "europe-west2"
  network         = "projects/p/global/networks/default"
  subnetwork      = "projects/p/regions/europe-west2/subnetworks/default"
  gateway_image   = "europe-west2-docker.pkg.dev/p/llmvega/llmvega@sha256:0000000000000000000000000000000000000000000000000000000000000000"
  dashboard_image = "europe-west2-docker.pkg.dev/p/llmvega/llmvega-dashboard:0.1.0"
  config = {
    model_groups = [{ name = "gemini", deployments = [{ provider = "vertex_ai", model = "gemini-2.5-flash", region = "europe-west2" }] }]
    server       = { request_body_limit_mb = 16 }
  }
  extra_secrets = { OPENAI_API_KEY = "openai-api-key" }
  gateway_roles = ["roles/aiplatform.user"]
}

run "configuration" {
  assert {
    condition     = yamldecode(google_storage_bucket_object.config.content).server.request_body_limit_mb == 16 && yamldecode(google_storage_bucket_object.config.content).server.port == 4000
    error_message = "the given server settings must be kept, with the module's laid over them"
  }
  assert {
    condition     = yamldecode(google_storage_bucket_object.config.content).server.public_url == "https://llmvega-dashboard-123456789012.europe-west2.run.app"
    error_message = "links in emails must point at the dashboard's address"
  }
  assert {
    condition     = yamldecode(google_storage_bucket_object.config.content).database.url == "$${env:LV_DATABASE_URL}" && yamldecode(google_storage_bucket_object.config.content).redis.url == "$${env:LV_REDIS_URL}"
    error_message = "no secret may be written into the configuration file"
  }
  assert {
    condition     = !strcontains(google_storage_bucket_object.config.content, "mock-redis-auth-string") && !strcontains(google_storage_bucket_object.config.content, random_password.db.result)
    error_message = "the configuration in Cloud Storage must not hold secrets"
  }
  assert {
    condition     = google_secret_manager_secret_version.this["LV_DATABASE_URL"].secret_data == "postgres://llmvega:${random_password.db.result}@10.30.0.5:5432/llmvega?sslmode=require"
    error_message = "the database must be reached at its private address over TLS"
  }
}

run "gateway_service" {
  assert {
    condition     = google_cloud_run_v2_service.gateway.template[0].containers[0].args == tolist(["serve"]) && google_cloud_run_v2_service.gateway.template[0].scaling[0].min_instance_count == 2
    error_message = "the gateway must serve, with two instances at least"
  }
  assert {
    condition     = contains([for e in google_cloud_run_v2_service.gateway.template[0].containers[0].env : e.value if e.name == "LV_CONFIG"], "gs://p-llmvega-config/llmvega.yaml")
    error_message = "the gateway must read its configuration from the bucket"
  }
  assert {
    condition     = contains([for e in google_cloud_run_v2_service.gateway.template[0].containers[0].env : e.value if e.name == "LV_LOG_FORMAT"], "json")
    error_message = "the gateway must log JSON, which Cloud Logging reads as fields"
  }
  assert {
    condition     = toset([for e in google_cloud_run_v2_service.gateway.template[0].containers[0].env : e.name if length(e.value_source) > 0]) == toset(["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY", "LV_DATABASE_URL", "LV_REDIS_URL", "OPENAI_API_KEY"])
    error_message = "every key and the extra secrets must reach the gateway from Secret Manager"
  }
  assert {
    condition     = google_cloud_run_v2_service.gateway.template[0].containers[0].resources[0].cpu_idle == false
    error_message = "background work needs the CPU between requests"
  }
  assert {
    condition     = google_cloud_run_v2_service.gateway.template[0].vpc_access[0].egress == "PRIVATE_RANGES_ONLY"
    error_message = "only private traffic goes through the network"
  }
  assert {
    condition     = contains([for e in google_cloud_run_v2_service.dashboard[0].template[0].containers[0].env : e.value if e.name == "LLMVEGA_API_URL"], "https://llmvega-gateway-123456789012.europe-west2.run.app")
    error_message = "the dashboard must call the gateway"
  }
  assert {
    condition     = length(google_project_iam_member.gateway) == 1 && length(google_secret_manager_secret_iam_member.extra) == 1
    error_message = "the gateway's roles and extra secrets must be granted"
  }
}

run "data_stays_private" {
  assert {
    condition     = !google_sql_database_instance.this.settings[0].ip_configuration[0].ipv4_enabled && google_sql_database_instance.this.settings[0].ip_configuration[0].ssl_mode == "ENCRYPTED_ONLY"
    error_message = "the database must have no public address and accept only TLS"
  }
  assert {
    condition     = google_sql_database_instance.this.deletion_protection && google_sql_database_instance.this.settings[0].backup_configuration[0].point_in_time_recovery_enabled
    error_message = "the database must be protected from deletion and recoverable to a point in time"
  }
  assert {
    condition     = google_redis_instance.this.auth_enabled
    error_message = "the cache must need its AUTH string"
  }
  assert {
    condition     = google_storage_bucket.config.public_access_prevention == "enforced" && google_storage_bucket.config.uniform_bucket_level_access
    error_message = "the configuration bucket must not be public"
  }
}

run "without_the_dashboard_or_master_key" {
  variables {
    dashboard_image               = ""
    bootstrap_master_key          = false
    create_private_service_access = false
  }
  assert {
    condition     = length(google_cloud_run_v2_service.dashboard) == 0
    error_message = "no dashboard was asked for"
  }
  assert {
    condition     = !can(yamldecode(google_storage_bucket_object.config.content).auth.master_key)
    error_message = "the master key must be left out once the owner exists"
  }
  assert {
    condition     = yamldecode(google_storage_bucket_object.config.content).server.public_url == "https://llmvega-gateway-123456789012.europe-west2.run.app"
    error_message = "without the dashboard, links point at the API"
  }
  assert {
    condition     = length(google_service_networking_connection.services) == 0
    error_message = "the network's existing private service access must be used"
  }
}

run "first_owner_job" {
  variables {
    owner_email = "owner@example.com"
  }
  assert {
    condition     = google_cloud_run_v2_job.setup_owner[0].template[0].template[0].containers[0].args == tolist(["setup", "owner", "--email", "owner@example.com"])
    error_message = "the job must invite the given owner"
  }
  assert {
    condition     = google_cloud_run_v2_job.setup_owner[0].template[0].template[0].service_account == google_service_account.gateway.email
    error_message = "the job must run as the gateway, to read its configuration and keys"
  }
  assert {
    condition     = output.setup_owner_command == "gcloud run jobs execute llmvega-setup-owner --project p --region europe-west2 --wait"
    error_message = "the command to run the job"
  }
}

run "backups_kept_at_least_as_long_as_the_transaction_logs" {
  command = plan
  variables {
    db_backup_retention_days = 1
  }
  expect_failures = [var.db_backup_retention_days]
}
