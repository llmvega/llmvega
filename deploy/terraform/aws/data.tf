# PostgreSQL, Valkey, the keys, and the configuration file.

resource "random_password" "db" {
  length  = 40
  special = false
}

resource "aws_db_subnet_group" "this" {
  name_prefix = "${var.name}-"
  subnet_ids  = var.private_subnet_ids
  tags        = local.tags
}

resource "aws_db_instance" "this" {
  identifier_prefix = "${var.name}-"
  engine            = "postgres"
  engine_version    = "17"
  instance_class    = var.db_instance_class
  db_name           = "llmvega"
  username          = "llmvega"
  password          = random_password.db.result

  allocated_storage     = var.db_allocated_storage
  max_allocated_storage = var.db_allocated_storage * 10
  storage_type          = "gp3"
  storage_encrypted     = true

  db_subnet_group_name   = aws_db_subnet_group.this.name
  vpc_security_group_ids = [aws_security_group.data.id]
  publicly_accessible    = false
  multi_az               = var.db_multi_az

  backup_retention_period    = var.db_backup_retention_days
  copy_tags_to_snapshot      = true
  deletion_protection        = var.deletion_protection
  skip_final_snapshot        = false
  final_snapshot_identifier  = "${var.name}-final"
  auto_minor_version_upgrade = true
  apply_immediately          = false

  tags = local.tags
}

resource "random_password" "cache" {
  length  = 64
  special = false
}

resource "aws_elasticache_subnet_group" "this" {
  name       = "${var.name}-cache"
  subnet_ids = var.private_subnet_ids
  tags       = local.tags
}

resource "aws_elasticache_replication_group" "this" {
  replication_group_id = "${var.name}-cache"
  description          = "LLMVega routing state, rate limits and event queues"
  engine               = "valkey"
  engine_version       = "8.0"
  node_type            = var.cache_node_type
  num_cache_clusters   = 1 + var.cache_replicas
  port                 = 6379

  automatic_failover_enabled = var.cache_replicas > 0
  multi_az_enabled           = var.cache_replicas > 0
  subnet_group_name          = aws_elasticache_subnet_group.this.name
  security_group_ids         = [aws_security_group.data.id]

  at_rest_encryption_enabled = true
  transit_encryption_enabled = true
  auth_token                 = random_password.cache.result

  tags = local.tags
}

# Generated once and kept: changing LV_KEY_PEPPER or LV_SECRETS_KEY later makes every key and stored
# secret unreadable. They are in Terraform's state too, so keep the state encrypted (BACKUPS.md).
resource "random_password" "key" {
  for_each = toset(["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY"])
  length   = 48
  special  = false
}

resource "aws_secretsmanager_secret" "this" {
  name_prefix = "${var.name}-"
  description = "LLMVega's keys and connection URLs"
  tags        = local.tags
}

resource "aws_secretsmanager_secret_version" "this" {
  secret_id = aws_secretsmanager_secret.this.id
  secret_string = jsonencode({
    LV_MASTER_KEY   = "sk-${random_password.key["LV_MASTER_KEY"].result}"
    LV_KEY_PEPPER   = random_password.key["LV_KEY_PEPPER"].result
    LV_SECRETS_KEY  = random_password.key["LV_SECRETS_KEY"].result
    LV_DATABASE_URL = "postgres://llmvega:${random_password.db.result}@${aws_db_instance.this.address}:${aws_db_instance.this.port}/llmvega?sslmode=require"
    LV_REDIS_URL    = "rediss://:${random_password.cache.result}@${aws_elasticache_replication_group.this.primary_endpoint_address}:6379"
  })
}

resource "aws_s3_bucket" "config" {
  bucket_prefix = "${var.name}-config-"
  tags          = local.tags
}

resource "aws_s3_bucket_public_access_block" "config" {
  bucket                  = aws_s3_bucket.config.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_versioning" "config" {
  bucket = aws_s3_bucket.config.id
  versioning_configuration { status = "Enabled" }
}

resource "aws_s3_object" "config" {
  bucket                 = aws_s3_bucket.config.id
  key                    = "llmvega.yaml"
  content                = yamlencode(local.config)
  content_type           = "application/yaml"
  server_side_encryption = "AES256"
}
