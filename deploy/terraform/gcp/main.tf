# LLMVega on Google Cloud: the gateway (and dashboard) on Cloud Run, PostgreSQL on Cloud SQL with a
# private address, Redis on Memorystore, keys in Secret Manager, and the configuration in Cloud
# Storage, which the gateway reads at start (LV_CONFIG=gs://…).

locals {
  dashboard = var.dashboard_image != ""
  labels    = merge({ application = "llmvega", managed-by = "terraform" }, var.labels)
  # Cloud Run's own address is known only once the service exists, which needs the configuration;
  # its predictable form is used instead.
  run_url    = "https://${var.name}-gateway-${data.google_project.this.number}.${var.region}.run.app"
  dash_url   = "https://${var.name}-dashboard-${data.google_project.this.number}.${var.region}.run.app"
  public_url = var.public_url != "" ? var.public_url : (local.dashboard ? local.dash_url : local.run_url)

  config = merge(var.config, {
    server = merge(try(var.config.server, {}), {
      host            = "0.0.0.0"
      port            = 4000
      public_url      = local.public_url
      trusted_proxies = var.trusted_proxies
    })
    auth = merge(try(var.config.auth, {}), merge(
      { key_pepper = "$${env:LV_KEY_PEPPER}" },
      var.bootstrap_master_key ? { master_key = "$${env:LV_MASTER_KEY}" } : {},
    ))
    secrets  = { active = "k1", keys = { k1 = "$${env:LV_SECRETS_KEY}" } }
    database = merge(try(var.config.database, {}), { url = "$${env:LV_DATABASE_URL}" })
    redis    = merge(try(var.config.redis, {}), { url = "$${env:LV_REDIS_URL}" })
  })

  # Each key in a secret of its own, as Cloud Run takes them.
  generated = {
    LV_MASTER_KEY   = "sk-${random_password.key["LV_MASTER_KEY"].result}"
    LV_KEY_PEPPER   = random_password.key["LV_KEY_PEPPER"].result
    LV_SECRETS_KEY  = random_password.key["LV_SECRETS_KEY"].result
    LV_DATABASE_URL = "postgres://llmvega:${random_password.db.result}@${google_sql_database_instance.this.private_ip_address}:5432/llmvega?sslmode=require"
    LV_REDIS_URL    = "redis://:${google_redis_instance.this.auth_string}@${google_redis_instance.this.host}:${google_redis_instance.this.port}"
  }
  secret_names = toset(["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY", "LV_DATABASE_URL", "LV_REDIS_URL"])
}

data "google_project" "this" {
  project_id = var.project_id
}

# Cloud SQL's private address, through a range reserved on the network for Google's services.
resource "google_compute_global_address" "services" {
  count         = var.create_private_service_access ? 1 : 0
  project       = var.project_id
  name          = "${var.name}-google-services"
  purpose       = "VPC_PEERING"
  address_type  = "INTERNAL"
  prefix_length = 20
  network       = var.network
}

resource "google_service_networking_connection" "services" {
  count                   = var.create_private_service_access ? 1 : 0
  network                 = var.network
  service                 = "servicenetworking.googleapis.com"
  reserved_peering_ranges = [google_compute_global_address.services[0].name]
}

resource "random_password" "db" {
  length  = 40
  special = false
}

resource "google_sql_database_instance" "this" {
  project             = var.project_id
  name                = "${var.name}-db"
  region              = var.region
  database_version    = "POSTGRES_17"
  deletion_protection = var.deletion_protection

  settings {
    tier              = var.db_tier
    edition           = "ENTERPRISE"
    availability_type = var.db_availability_type
    disk_type         = "PD_SSD"
    disk_size         = var.db_disk_size_gb
    disk_autoresize   = true
    user_labels       = local.labels

    ip_configuration {
      ipv4_enabled    = false
      private_network = var.network
      ssl_mode        = "ENCRYPTED_ONLY"
    }
    backup_configuration {
      enabled                        = true
      point_in_time_recovery_enabled = true
      transaction_log_retention_days = 7
      backup_retention_settings {
        retained_backups = var.db_backup_retention_days
      }
    }
    maintenance_window {
      day  = 7
      hour = 3
    }
    insights_config {
      query_insights_enabled = true
    }
  }

  depends_on = [google_service_networking_connection.services]
}

resource "google_sql_database" "this" {
  project  = var.project_id
  name     = "llmvega"
  instance = google_sql_database_instance.this.name
  # The database goes with the instance. Dropping it on its own fails while the gateway is still
  # connected, and would lose the data if it ever worked.
  deletion_policy = "ABANDON"
}

resource "google_sql_user" "this" {
  project  = var.project_id
  name     = "llmvega"
  instance = google_sql_database_instance.this.name
  password = random_password.db.result
  # The user owns the gateway's tables, so Cloud SQL refuses to drop it; it goes with the instance.
  deletion_policy = "ABANDON"
}

# Reached over the private network with AUTH. In-transit encryption is off: Memorystore signs its
# certificates with a private authority of its own, which the gateway's Redis client does not trust.
resource "google_redis_instance" "this" {
  project            = var.project_id
  name               = "${var.name}-cache"
  region             = var.region
  tier               = var.cache_tier
  memory_size_gb     = var.cache_memory_size_gb
  redis_version      = "REDIS_7_2"
  authorized_network = var.network
  auth_enabled       = true
  labels             = local.labels
}

# Generated once and kept: changing LV_KEY_PEPPER or LV_SECRETS_KEY later makes every key and stored
# secret unreadable. They are in Terraform's state too, so keep the state encrypted (BACKUPS.md).
resource "random_password" "key" {
  for_each = toset(["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY"])
  length   = 48
  special  = false
}

resource "google_secret_manager_secret" "this" {
  for_each  = local.secret_names
  project   = var.project_id
  secret_id = "${var.name}-${lower(replace(each.key, "_", "-"))}"
  labels    = local.labels
  replication {
    auto {}
  }
}

resource "google_secret_manager_secret_version" "this" {
  for_each    = local.secret_names
  secret      = google_secret_manager_secret.this[each.key].id
  secret_data = local.generated[each.key]
}

resource "google_storage_bucket" "config" {
  project                     = var.project_id
  name                        = "${var.project_id}-${var.name}-config"
  location                    = var.region
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  labels                      = local.labels
  # Without deletion protection a teardown also removes the config files and their old versions.
  force_destroy = !var.deletion_protection
  versioning {
    enabled = true
  }
}

resource "google_storage_bucket_object" "config" {
  bucket       = google_storage_bucket.config.name
  name         = "llmvega.yaml"
  content      = yamlencode(local.config)
  content_type = "application/yaml"
}
