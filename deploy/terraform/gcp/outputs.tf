output "api_url" {
  value = google_cloud_run_v2_service.gateway.uri
}

output "dashboard_url" {
  value = local.dashboard ? google_cloud_run_v2_service.dashboard[0].uri : null
}

output "public_url" {
  description = "What the configuration gives as server.public_url; set public_url if it differs from where people open it."
  value       = local.public_url
}

output "secret_ids" {
  description = "LLMVega's keys and connection URLs. Back up LV_KEY_PEPPER and LV_SECRETS_KEY apart from the database (BACKUPS.md)."
  value       = { for k, s in google_secret_manager_secret.this : k => s.id }
}

output "database_instance" {
  value = google_sql_database_instance.this.connection_name
}

output "config_location" {
  value = "gs://${google_storage_bucket.config.name}/${google_storage_bucket_object.config.name}"
}

output "gateway_service_account" {
  description = "The gateway's identity: give it what its providers need (such as Vertex AI), or use gateway_roles."
  value       = google_service_account.gateway.email
}

output "setup_owner_command" {
  description = "Invites owner_email as the first owner; the link is printed to the job's log."
  value       = var.owner_email != "" ? "gcloud run jobs execute ${google_cloud_run_v2_job.setup_owner[0].name} --project ${var.project_id} --region ${var.region} --wait" : null
}
