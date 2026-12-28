variable "name" {
  description = "Prefix for every resource's name."
  type        = string
  default     = "llmvega"
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,20}$", var.name))
    error_message = "name: 2 to 21 lower-case letters, digits and hyphens, starting with a letter."
  }
}

variable "vpc_id" {
  description = "The VPC to run in."
  type        = string
}

variable "private_subnet_ids" {
  description = "Subnets for the tasks, the database and the cache (at least two zones), with a route out to the providers (a NAT gateway)."
  type        = list(string)
  validation {
    condition     = length(var.private_subnet_ids) >= 2
    error_message = "private_subnet_ids: at least two, in different zones."
  }
}

variable "public_subnet_ids" {
  description = "Subnets for the load balancer (at least two zones)."
  type        = list(string)
  validation {
    condition     = length(var.public_subnet_ids) >= 2
    error_message = "public_subnet_ids: at least two, in different zones."
  }
}

variable "certificate_arn" {
  description = "ACM certificate for the load balancer, covering gateway_host and dashboard_host."
  type        = string
}

variable "gateway_host" {
  description = "Host name of the API, such as api.llmvega.example.com. Point it at the load balancer (output load_balancer_dns_name)."
  type        = string
}

variable "dashboard_host" {
  description = "Host name of the dashboard, such as llmvega.example.com; empty for no dashboard."
  type        = string
  default     = ""
}

variable "gateway_image" {
  description = "The gateway image, best pinned by digest (repository@sha256:…)."
  type        = string
}

variable "dashboard_image" {
  description = "The dashboard image; needed with dashboard_host."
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
  description = "More environment variables taken from Secrets Manager or Parameter Store, such as provider keys: name => ARN (or ARN:json-key::)."
  type        = map(string)
  default     = {}
}

variable "bootstrap_master_key" {
  description = "Keep a master key, for making the first owner. Set false once `llmvega setup owner` has made one."
  type        = bool
  default     = true
}

variable "gateway_count" {
  description = "Gateway tasks to run (the least, with autoscaling)."
  type        = number
  default     = 2
}

variable "gateway_max_count" {
  description = "Most gateway tasks autoscaling may run; equal to gateway_count for none."
  type        = number
  default     = 10
}

variable "gateway_cpu" {
  description = "Fargate CPU units per gateway task."
  type        = number
  default     = 1024
}

variable "gateway_memory" {
  description = "MiB per gateway task."
  type        = number
  default     = 2048
}

variable "db_instance_class" {
  type    = string
  default = "db.t4g.medium"
}

variable "db_allocated_storage" {
  description = "GiB to start with; storage grows by itself up to ten times this."
  type        = number
  default     = 50
}

variable "db_multi_az" {
  description = "A standby in another zone."
  type        = bool
  default     = true
}

variable "db_backup_retention_days" {
  type    = number
  default = 14
}

variable "cache_node_type" {
  type    = string
  default = "cache.t4g.small"
}

variable "cache_replicas" {
  description = "Read replicas beside the primary, for failover; 0 for none."
  type        = number
  default     = 1
}

variable "deletion_protection" {
  description = "Refuse to delete the database and load balancer; turn off before destroying."
  type        = bool
  default     = true
}

variable "log_retention_days" {
  type    = number
  default = 30
}

variable "task_role_policy_arns" {
  description = "More policies for the gateway's task role, such as one allowing bedrock:InvokeModel."
  type        = list(string)
  default     = []
}

variable "tags" {
  type    = map(string)
  default = {}
}
