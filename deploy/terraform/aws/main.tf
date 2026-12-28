# LLMVega on AWS: the gateway (and dashboard) on ECS Fargate behind an Application Load Balancer,
# PostgreSQL on RDS, Valkey on ElastiCache, keys in Secrets Manager, and the configuration in S3,
# which the gateway reads at start (LV_CONFIG=s3://…).

data "aws_region" "current" {}

data "aws_vpc" "this" {
  id = var.vpc_id
}

locals {
  dashboard  = var.dashboard_host != ""
  tags       = merge({ application = "llmvega", managed-by = "terraform" }, var.tags)
  region     = data.aws_region.current.region
  public_url = local.dashboard ? "https://${var.dashboard_host}" : "https://${var.gateway_host}"

  # What the module decides, laid over the given configuration.
  config = merge(var.config, {
    server = merge(try(var.config.server, {}), {
      host       = "0.0.0.0"
      port       = 4000
      public_url = local.public_url
      # The load balancer, and the dashboard behind it, pass on the caller's address.
      trusted_proxies = [data.aws_vpc.this.cidr_block]
    })
    auth = merge(try(var.config.auth, {}), merge(
      { key_pepper = "$${env:LV_KEY_PEPPER}" },
      var.bootstrap_master_key ? { master_key = "$${env:LV_MASTER_KEY}" } : {},
    ))
    secrets  = { active = "k1", keys = { k1 = "$${env:LV_SECRETS_KEY}" } }
    database = merge(try(var.config.database, {}), { url = "$${env:LV_DATABASE_URL}" })
    redis    = merge(try(var.config.redis, {}), { url = "$${env:LV_REDIS_URL}" })
  })
}

resource "aws_security_group" "alb" {
  name_prefix = "${var.name}-alb-"
  description = "LLMVega load balancer"
  vpc_id      = var.vpc_id
  tags        = local.tags
  lifecycle { create_before_destroy = true }
}

resource "aws_vpc_security_group_ingress_rule" "alb" {
  for_each          = toset(["80", "443"])
  security_group_id = aws_security_group.alb.id
  description       = "HTTP${each.key == "443" ? "S" : " (redirected)"} from anywhere"
  cidr_ipv4         = "0.0.0.0/0"
  ip_protocol       = "tcp"
  from_port         = tonumber(each.key)
  to_port           = tonumber(each.key)
}

resource "aws_vpc_security_group_egress_rule" "alb" {
  for_each                     = { gateway = 4000, dashboard = 3000 }
  security_group_id            = aws_security_group.alb.id
  description                  = "To the ${each.key}"
  referenced_security_group_id = aws_security_group.tasks.id
  ip_protocol                  = "tcp"
  from_port                    = each.value
  to_port                      = each.value
}

resource "aws_security_group" "tasks" {
  name_prefix = "${var.name}-tasks-"
  description = "LLMVega gateway and dashboard tasks"
  vpc_id      = var.vpc_id
  tags        = local.tags
  lifecycle { create_before_destroy = true }
}

resource "aws_vpc_security_group_ingress_rule" "tasks" {
  for_each                     = { gateway = 4000, dashboard = 3000 }
  security_group_id            = aws_security_group.tasks.id
  description                  = "The ${each.key}, from the load balancer"
  referenced_security_group_id = aws_security_group.alb.id
  ip_protocol                  = "tcp"
  from_port                    = each.value
  to_port                      = each.value
}

# Providers, secret managers and the images are on the internet.
resource "aws_vpc_security_group_egress_rule" "tasks" {
  security_group_id = aws_security_group.tasks.id
  description       = "Anywhere"
  cidr_ipv4         = "0.0.0.0/0"
  ip_protocol       = "-1"
}

resource "aws_security_group" "data" {
  name_prefix = "${var.name}-data-"
  description = "LLMVega database and cache"
  vpc_id      = var.vpc_id
  tags        = local.tags
  lifecycle { create_before_destroy = true }
}

resource "aws_vpc_security_group_ingress_rule" "data" {
  for_each                     = { postgres = 5432, valkey = 6379 }
  security_group_id            = aws_security_group.data.id
  description                  = "${each.key}, from the gateway"
  referenced_security_group_id = aws_security_group.tasks.id
  ip_protocol                  = "tcp"
  from_port                    = each.value
  to_port                      = each.value
}
