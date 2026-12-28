# The module, applied against mocked providers: nothing is created in AWS. Run with
#   terraform init -backend=false && terraform test

mock_provider "aws" {
  mock_data "aws_region" {
    defaults = { region = "eu-west-2" }
  }
  mock_data "aws_vpc" {
    defaults = { cidr_block = "10.20.0.0/16" }
  }
  mock_data "aws_iam_policy_document" {
    defaults = { json = "{\"Version\":\"2012-10-17\",\"Statement\":[]}" }
  }
  mock_resource "aws_iam_role" {
    defaults = { arn = "arn:aws:iam::111122223333:role/llmvega-role" }
  }
  mock_resource "aws_lb" {
    defaults = { arn = "arn:aws:elasticloadbalancing:eu-west-2:111122223333:loadbalancer/app/llmvega/abc" }
  }
  mock_resource "aws_lb_target_group" {
    defaults = { arn = "arn:aws:elasticloadbalancing:eu-west-2:111122223333:targetgroup/llmvega/abc" }
  }
  mock_resource "aws_lb_listener" {
    defaults = { arn = "arn:aws:elasticloadbalancing:eu-west-2:111122223333:listener/app/llmvega/abc/def" }
  }
  mock_resource "aws_ecs_cluster" {
    defaults = { arn = "arn:aws:ecs:eu-west-2:111122223333:cluster/llmvega", id = "arn:aws:ecs:eu-west-2:111122223333:cluster/llmvega" }
  }
  mock_resource "aws_ecs_task_definition" {
    defaults = { arn = "arn:aws:ecs:eu-west-2:111122223333:task-definition/llmvega:1" }
  }
  mock_resource "aws_secretsmanager_secret" {
    defaults = { arn = "arn:aws:secretsmanager:eu-west-2:111122223333:secret:llmvega-AbCdEf" }
  }
  mock_resource "aws_s3_bucket" {
    defaults = { id = "llmvega-config-1234", arn = "arn:aws:s3:::llmvega-config-1234" }
  }
  mock_resource "aws_db_instance" {
    defaults = { address = "llmvega-db.abc.eu-west-2.rds.amazonaws.com", port = 5432 }
  }
  mock_resource "aws_elasticache_replication_group" {
    defaults = { primary_endpoint_address = "master.llmvega-cache.abc.euw2.cache.amazonaws.com" }
  }
}

mock_provider "random" {
  mock_resource "random_password" {
    defaults = { result = "Mock0Password0That0Is0Long0Enough0For0Every0Rule" }
  }
}

variables {
  vpc_id             = "vpc-0123"
  private_subnet_ids = ["subnet-a", "subnet-b"]
  public_subnet_ids  = ["subnet-c", "subnet-d"]
  certificate_arn    = "arn:aws:acm:eu-west-2:111122223333:certificate/abc"
  gateway_host       = "api.llmvega.example.com"
  dashboard_host     = "llmvega.example.com"
  gateway_image      = "ghcr.io/example/llmvega@sha256:0000000000000000000000000000000000000000000000000000000000000000"
  dashboard_image    = "ghcr.io/example/llmvega-dashboard:0.1.0"
  config = {
    model_groups = [{ name = "gpt", deployments = [{ provider = "openai", model = "gpt-4o-mini", api_key = "$${env:OPENAI_API_KEY}" }] }]
    server       = { request_body_limit_mb = 16 }
  }
  extra_secrets = { OPENAI_API_KEY = "arn:aws:secretsmanager:eu-west-2:111122223333:secret:openai-XyZ" }
}

run "configuration" {
  assert {
    condition     = yamldecode(aws_s3_object.config.content).server.trusted_proxies == ["10.20.0.0/16"]
    error_message = "the load balancer's network must be trusted to pass on callers' addresses"
  }
  assert {
    condition     = yamldecode(aws_s3_object.config.content).server.request_body_limit_mb == 16 && yamldecode(aws_s3_object.config.content).server.port == 4000
    error_message = "the given server settings must be kept, with the module's laid over them"
  }
  assert {
    condition     = yamldecode(aws_s3_object.config.content).server.public_url == "https://llmvega.example.com"
    error_message = "links in emails must point at the dashboard"
  }
  assert {
    condition     = yamldecode(aws_s3_object.config.content).database.url == "$${env:LV_DATABASE_URL}" && yamldecode(aws_s3_object.config.content).auth.master_key == "$${env:LV_MASTER_KEY}"
    error_message = "no secret may be written into the configuration file"
  }
  assert {
    condition     = length(yamldecode(aws_s3_object.config.content).model_groups) == 1
    error_message = "the given model groups must be kept"
  }
  assert {
    condition     = !strcontains(aws_s3_object.config.content, random_password.db.result) && !strcontains(aws_s3_object.config.content, random_password.key["LV_SECRETS_KEY"].result)
    error_message = "the configuration in S3 must not hold secrets"
  }
}

run "gateway_task" {
  assert {
    condition     = jsondecode(aws_ecs_task_definition.gateway.container_definitions)[0].user == "65532:65532" && jsondecode(aws_ecs_task_definition.gateway.container_definitions)[0].readonlyRootFilesystem
    error_message = "the gateway must run as its non-root user on a read-only root"
  }
  assert {
    condition     = contains([for e in jsondecode(aws_ecs_task_definition.gateway.container_definitions)[0].environment : e.value if e.name == "LV_CONFIG"], "s3://llmvega-config-1234/llmvega.yaml")
    error_message = "the gateway must read its configuration from the bucket"
  }
  assert {
    condition     = toset([for s in jsondecode(aws_ecs_task_definition.gateway.container_definitions)[0].secrets : s.name]) == toset(["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY", "LV_DATABASE_URL", "LV_REDIS_URL", "OPENAI_API_KEY"])
    error_message = "every key and the extra secrets must reach the gateway"
  }
  assert {
    condition     = jsondecode(aws_ecs_task_definition.gateway.container_definitions)[0].healthCheck.command == ["CMD", "/usr/local/bin/llmvega", "health"]
    error_message = "ECS must check the gateway with its own health command"
  }
  assert {
    condition     = aws_ecs_service.gateway.deployment_minimum_healthy_percent == 100 && aws_ecs_service.gateway.deployment_circuit_breaker[0].rollback
    error_message = "upgrades must be rolling, and rolled back when they fail"
  }
  assert {
    condition     = length(aws_appautoscaling_policy.gateway) == 1
    error_message = "the gateway scales by default"
  }
}

run "first_owner" {
  assert {
    condition     = strcontains(output.setup_owner_command, "--cluster llmvega") && strcontains(output.setup_owner_command, "subnets=[subnet-a,subnet-b]") && strcontains(output.setup_owner_command, "\"command\":[\"setup\",\"owner\",\"--email\"")
    error_message = "the command must run the gateway task in the private subnets with setup owner"
  }
}

run "data_stays_private" {
  assert {
    condition     = !aws_db_instance.this.publicly_accessible && aws_db_instance.this.storage_encrypted && aws_db_instance.this.deletion_protection && !aws_db_instance.this.skip_final_snapshot
    error_message = "the database must be private, encrypted and protected from deletion"
  }
  assert {
    condition     = strcontains(jsondecode(aws_secretsmanager_secret_version.this.secret_string).LV_DATABASE_URL, "sslmode=require")
    error_message = "the database must be reached over TLS"
  }
  assert {
    condition     = aws_elasticache_replication_group.this.transit_encryption_enabled && aws_elasticache_replication_group.this.at_rest_encryption_enabled && startswith(jsondecode(aws_secretsmanager_secret_version.this.secret_string).LV_REDIS_URL, "rediss://")
    error_message = "the cache must be encrypted and reached over TLS"
  }
  assert {
    condition     = alltrue([for r in aws_vpc_security_group_ingress_rule.data : r.referenced_security_group_id == aws_security_group.tasks.id])
    error_message = "only the tasks may reach the database and cache"
  }
  assert {
    condition     = alltrue([for r in aws_vpc_security_group_ingress_rule.tasks : r.referenced_security_group_id == aws_security_group.alb.id])
    error_message = "only the load balancer may reach the tasks"
  }
  assert {
    condition     = aws_s3_bucket_public_access_block.config.restrict_public_buckets && aws_s3_bucket_public_access_block.config.block_public_policy
    error_message = "the configuration bucket must not be public"
  }
}

run "without_the_dashboard_or_master_key" {
  variables {
    dashboard_host       = ""
    dashboard_image      = ""
    bootstrap_master_key = false
    gateway_max_count    = 2
  }
  assert {
    condition     = length(aws_ecs_service.dashboard) == 0 && length(aws_lb_target_group.dashboard) == 0
    error_message = "no dashboard was asked for"
  }
  assert {
    condition     = !can(yamldecode(aws_s3_object.config.content).auth.master_key)
    error_message = "the master key must be left out once the owner exists"
  }
  assert {
    condition     = yamldecode(aws_s3_object.config.content).server.public_url == "https://api.llmvega.example.com"
    error_message = "without the dashboard, links point at the API"
  }
  assert {
    condition     = length(aws_appautoscaling_target.gateway) == 0
    error_message = "no autoscaling when the most equals the least"
  }
}

run "a_dashboard_needs_its_image" {
  command = plan
  variables {
    dashboard_image = ""
  }
  expect_failures = [aws_ecs_task_definition.dashboard]
}

run "subnets_in_two_zones" {
  command = plan
  variables {
    private_subnet_ids = ["subnet-a"]
  }
  expect_failures = [var.private_subnet_ids]
}
