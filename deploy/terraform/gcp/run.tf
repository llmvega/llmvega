# The gateway and dashboard on Cloud Run, and what the gateway may read.

resource "google_service_account" "gateway" {
  project      = var.project_id
  account_id   = "${var.name}-gateway"
  display_name = "LLMVega gateway"
}

resource "google_secret_manager_secret_iam_member" "gateway" {
  for_each  = local.secret_names
  project   = var.project_id
  secret_id = google_secret_manager_secret.this[each.key].secret_id
  role      = "roles/secretmanager.secretAccessor"
  member    = google_service_account.gateway.member
}

resource "google_secret_manager_secret_iam_member" "extra" {
  for_each  = var.extra_secrets
  project   = var.project_id
  secret_id = each.value
  role      = "roles/secretmanager.secretAccessor"
  member    = google_service_account.gateway.member
}

resource "google_storage_bucket_iam_member" "gateway" {
  bucket = google_storage_bucket.config.name
  role   = "roles/storage.objectViewer"
  member = google_service_account.gateway.member
}

resource "google_project_iam_member" "gateway" {
  for_each = toset(var.gateway_roles)
  project  = var.project_id
  role     = each.value
  member   = google_service_account.gateway.member
}

resource "google_cloud_run_v2_service" "gateway" {
  project             = var.project_id
  name                = "${var.name}-gateway"
  location            = var.region
  ingress             = "INGRESS_TRAFFIC_ALL"
  deletion_protection = var.deletion_protection
  labels              = local.labels

  template {
    service_account = google_service_account.gateway.email
    # Streams can last a long time.
    timeout                          = "3600s"
    max_instance_request_concurrency = 250
    scaling {
      min_instance_count = var.gateway_min_instances
      max_instance_count = var.gateway_max_instances
    }
    # The database and cache are on the private network; providers are reached directly.
    vpc_access {
      egress = "PRIVATE_RANGES_ONLY"
      network_interfaces {
        network    = var.network
        subnetwork = var.subnetwork
      }
    }
    containers {
      image = var.gateway_image
      args  = ["serve"]
      ports {
        container_port = 4000
      }
      env {
        name  = "LV_CONFIG"
        value = "gs://${google_storage_bucket.config.name}/${google_storage_bucket_object.config.name}"
      }
      # One JSON object a line, which Cloud Logging stores as fields rather than coloured text.
      env {
        name  = "LV_LOG_FORMAT"
        value = "json"
      }
      # A new configuration starts a new revision.
      env {
        name  = "LV_CONFIG_VERSION"
        value = google_storage_bucket_object.config.md5hash
      }
      dynamic "env" {
        for_each = local.secret_names
        content {
          name = env.value
          value_source {
            secret_key_ref {
              secret  = google_secret_manager_secret.this[env.value].secret_id
              version = "latest"
            }
          }
        }
      }
      dynamic "env" {
        for_each = var.extra_secrets
        content {
          name = env.key
          value_source {
            secret_key_ref {
              secret  = env.value
              version = "latest"
            }
          }
        }
      }
      resources {
        limits = { cpu = var.gateway_cpu, memory = var.gateway_memory }
        # Background work (usage writing, batches, alerts) runs between requests.
        cpu_idle = false
      }
      startup_probe {
        http_get {
          path = "/readyz"
        }
        period_seconds    = 2
        failure_threshold = 60
      }
      liveness_probe {
        http_get {
          path = "/healthz"
        }
        period_seconds = 15
      }
    }
  }

  depends_on = [
    google_secret_manager_secret_iam_member.gateway,
    google_secret_manager_secret_version.this,
    google_storage_bucket_iam_member.gateway,
  ]
}

# The gateway checks keys itself, so anyone may reach it.
resource "google_cloud_run_v2_service_iam_member" "gateway" {
  project  = var.project_id
  location = var.region
  name     = google_cloud_run_v2_service.gateway.name
  role     = "roles/run.invoker"
  member   = "allUsers"
}

resource "google_service_account" "dashboard" {
  count        = local.dashboard ? 1 : 0
  project      = var.project_id
  account_id   = "${var.name}-dashboard"
  display_name = "LLMVega dashboard"
}

resource "google_cloud_run_v2_service" "dashboard" {
  count               = local.dashboard ? 1 : 0
  project             = var.project_id
  name                = "${var.name}-dashboard"
  location            = var.region
  ingress             = "INGRESS_TRAFFIC_ALL"
  deletion_protection = var.deletion_protection
  labels              = local.labels

  template {
    service_account = google_service_account.dashboard[0].email
    scaling {
      min_instance_count = 1
      max_instance_count = 4
    }
    containers {
      image = var.dashboard_image
      ports {
        container_port = 3000
      }
      env {
        name  = "LLMVEGA_API_URL"
        value = google_cloud_run_v2_service.gateway.uri
      }
      resources {
        limits = { cpu = "1", memory = "512Mi" }
      }
      startup_probe {
        http_get {
          path = "/login"
        }
      }
    }
  }
}

resource "google_cloud_run_v2_service_iam_member" "dashboard" {
  count    = local.dashboard ? 1 : 0
  project  = var.project_id
  location = var.region
  name     = google_cloud_run_v2_service.dashboard[0].name
  role     = "roles/run.invoker"
  member   = "allUsers"
}

# Runs the gateway once, as it runs in the service, to invite the first owner; the link is printed
# to the job's log.
resource "google_cloud_run_v2_job" "setup_owner" {
  count               = var.owner_email != "" ? 1 : 0
  project             = var.project_id
  name                = "${var.name}-setup-owner"
  location            = var.region
  deletion_protection = false
  labels              = local.labels

  template {
    task_count = 1
    template {
      service_account = google_service_account.gateway.email
      max_retries     = 0
      vpc_access {
        egress = "PRIVATE_RANGES_ONLY"
        network_interfaces {
          network    = var.network
          subnetwork = var.subnetwork
        }
      }
      containers {
        image = var.gateway_image
        args  = ["setup", "owner", "--email", var.owner_email]
        env {
          name  = "LV_CONFIG"
          value = "gs://${google_storage_bucket.config.name}/${google_storage_bucket_object.config.name}"
        }
        env {
          name  = "LV_LOG_FORMAT"
          value = "json"
        }
        dynamic "env" {
          for_each = local.secret_names
          content {
            name = env.value
            value_source {
              secret_key_ref {
                secret  = google_secret_manager_secret.this[env.value].secret_id
                version = "latest"
              }
            }
          }
        }
        dynamic "env" {
          for_each = var.extra_secrets
          content {
            name = env.key
            value_source {
              secret_key_ref {
                secret  = env.value
                version = "latest"
              }
            }
          }
        }
      }
    }
  }

  depends_on = [google_secret_manager_secret_iam_member.gateway, google_storage_bucket_iam_member.gateway]
}
