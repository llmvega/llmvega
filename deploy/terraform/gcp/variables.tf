variable "project_id" {
  type = string
}

variable "region" {
  description = "Where everything runs, such as europe-west2."
  type        = string
}

variable "name" {
  description = "Prefix for every resource's name."
  type        = string
  default     = "llmvega"
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,20}$", var.name))
    error_message = "name: 2 to 21 lower-case letters, digits and hyphens, starting with a letter."
  }
}

variable "network" {
  description = "The VPC network's id (projects/…/global/networks/…), which the database and cache join privately."
  type        = string
}

variable "subnetwork" {
  description = "A subnetwork of it in `region`, for the gateway's traffic to the database and cache (Direct VPC egress)."
  type        = string
}

variable "create_private_service_access" {
  description = "Reserve a range and connect the network to Google's services, which Cloud SQL's private address needs. False if the network already has it."
  type        = bool
  default     = true
}

variable "gateway_image" {
  description = "The gateway image, in Artifact Registry or another registry Cloud Run can pull from; best pinned by digest."
  type        = string
}

variable "dashboard_image" {
  description = "The dashboard image; empty for no dashboard."
  type        = string
  default     = ""
}

variable "public_url" {
  description = "Where people open the dashboard (or the API without it), for links in emails. Defaults to the Cloud Run address."
  type        = string
  default     = ""
}

variable "config" {
  description = <<-EOT
    The gateway's configuration (llmvega.yaml) as an object: model_groups, routing and the rest.
    The module sets server.host, server.port, server.public_url, server.trusted_proxies, auth.master_key,
    auth.key_pepper, secrets, database and redis. Refer to secrets as "$${env:NAME}", given through
    extra_secrets.
  EOT
  type        = any
  default     = {}
}

variable "extra_secrets" {
  description = "More environment variables from Secret Manager, such as provider keys: name => secret id (projects/…/secrets/…, or just its name in this project)."
  type        = map(string)
  default     = {}
}

variable "trusted_proxies" {
  description = "Addresses whose X-Forwarded-For the gateway believes: Cloud Run's front end, which passes on the caller's address."
  type        = list(string)
  default     = ["169.254.0.0/16"]
}

variable "bootstrap_master_key" {
  description = "Keep a master key, for making the first owner. Set false once `llmvega setup owner` has made one."
  type        = bool
  default     = true
}

variable "gateway_min_instances" {
  type    = number
  default = 2
}

variable "gateway_max_instances" {
  type    = number
  default = 10
}

variable "gateway_cpu" {
  type    = string
  default = "2"
}

variable "gateway_memory" {
  type    = string
  default = "2Gi"
}

variable "gateway_roles" {
  description = "Project roles for the gateway's service account, such as roles/aiplatform.user for Vertex AI."
  type        = list(string)
  default     = []
}

variable "db_tier" {
  type    = string
  default = "db-custom-2-7680"
}

variable "db_availability_type" {
  description = "REGIONAL for a standby in another zone, ZONAL for none."
  type        = string
  default     = "REGIONAL"
}

variable "db_disk_size_gb" {
  description = "To start with; the disk grows by itself."
  type        = number
  default     = 50
}

variable "db_backup_retention_days" {
  description = "Backups kept: 7 at least, as Cloud SQL keeps 7 days of transaction logs for point-in-time recovery."
  type        = number
  default     = 14
  validation {
    condition     = var.db_backup_retention_days >= 7
    error_message = "db_backup_retention_days: 7 at least, as many as the 7 days of transaction logs kept."
  }
}

variable "cache_memory_size_gb" {
  type    = number
  default = 1
}

variable "cache_tier" {
  description = "STANDARD_HA for a replica to fail over to, BASIC for none."
  type        = string
  default     = "STANDARD_HA"
}

variable "deletion_protection" {
  description = "Refuse to delete the database and services; turn off before destroying."
  type        = bool
  default     = true
}

variable "labels" {
  type    = map(string)
  default = {}
}

variable "owner_email" {
  description = "Makes a Cloud Run job that invites this person as the first owner: run it with `gcloud run jobs execute` (output setup_owner_command), then remove this."
  type        = string
  default     = ""
}
