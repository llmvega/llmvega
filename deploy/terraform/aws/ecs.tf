# The tasks, their roles, and the load balancer in front of them.

resource "aws_cloudwatch_log_group" "this" {
  name              = "/llmvega/${var.name}"
  retention_in_days = var.log_retention_days
  tags              = local.tags
}

resource "aws_ecs_cluster" "this" {
  name = var.name
  setting {
    name  = "containerInsights"
    value = "enabled"
  }
  tags = local.tags
}

data "aws_iam_policy_document" "ecs_assume" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["ecs-tasks.amazonaws.com"]
    }
  }
}

# What ECS itself needs to start a task: pull the image, write logs, read the secrets.
resource "aws_iam_role" "execution" {
  name_prefix        = "${var.name}-exec-"
  assume_role_policy = data.aws_iam_policy_document.ecs_assume.json
  tags               = local.tags
}

resource "aws_iam_role_policy_attachment" "execution" {
  role       = aws_iam_role.execution.name
  policy_arn = "arn:aws:iam::aws:policy/service-role/AmazonECSTaskExecutionRolePolicy"
}

data "aws_iam_policy_document" "execution" {
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = [aws_secretsmanager_secret.this.arn]
  }
  dynamic "statement" {
    for_each = length(var.extra_secrets) > 0 ? [1] : []
    content {
      actions   = ["secretsmanager:GetSecretValue", "ssm:GetParameters"]
      resources = [for arn in values(var.extra_secrets) : regex("^(arn:[^:]+:[^:]+:[^:]+:[^:]+:[^:]+:[^:]+)", arn)[0]]
    }
  }
}

resource "aws_iam_role_policy" "execution" {
  role   = aws_iam_role.execution.id
  policy = data.aws_iam_policy_document.execution.json
}

# The gateway's own: read its configuration, and whatever task_role_policy_arns adds (Bedrock, …).
resource "aws_iam_role" "task" {
  name_prefix        = "${var.name}-task-"
  assume_role_policy = data.aws_iam_policy_document.ecs_assume.json
  tags               = local.tags
}

data "aws_iam_policy_document" "task" {
  statement {
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.config.arn}/${aws_s3_object.config.key}"]
  }
}

resource "aws_iam_role_policy" "task" {
  role   = aws_iam_role.task.id
  policy = data.aws_iam_policy_document.task.json
}

resource "aws_iam_role_policy_attachment" "task" {
  for_each   = toset(var.task_role_policy_arns)
  role       = aws_iam_role.task.name
  policy_arn = each.value
}

locals {
  secret_names = ["LV_MASTER_KEY", "LV_KEY_PEPPER", "LV_SECRETS_KEY", "LV_DATABASE_URL", "LV_REDIS_URL"]
  log_options = {
    awslogs-group  = aws_cloudwatch_log_group.this.name
    awslogs-region = local.region
  }
  hardened = {
    user                   = "65532:65532"
    readonlyRootFilesystem = true
    linuxParameters        = { capabilities = { drop = ["ALL"] }, initProcessEnabled = false }
  }
}

resource "aws_ecs_task_definition" "gateway" {
  family                   = "${var.name}-gateway"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = var.gateway_cpu
  memory                   = var.gateway_memory
  execution_role_arn       = aws_iam_role.execution.arn
  task_role_arn            = aws_iam_role.task.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = "ARM64"
  }
  # Writable places on a read-only root: the usage write-ahead log, and /tmp.
  volume { name = "state" }
  volume { name = "tmp" }

  container_definitions = jsonencode([merge(local.hardened, {
    name         = "gateway"
    image        = var.gateway_image
    essential    = true
    command      = ["serve"]
    portMappings = [{ containerPort = 4000, protocol = "tcp" }]
    environment = [
      { name = "LV_CONFIG", value = "s3://${aws_s3_bucket.config.id}/${aws_s3_object.config.key}" },
      { name = "AWS_REGION", value = local.region },
      # A new configuration starts new tasks.
      { name = "LV_CONFIG_VERSION", value = aws_s3_object.config.etag },
    ]
    secrets = concat(
      [for name in local.secret_names : { name = name, valueFrom = "${aws_secretsmanager_secret.this.arn}:${name}::" }],
      [for name, arn in var.extra_secrets : { name = name, valueFrom = arn }],
    )
    mountPoints = [
      { sourceVolume = "state", containerPath = "/var/lib/llmvega" },
      { sourceVolume = "tmp", containerPath = "/tmp" },
    ]
    healthCheck = {
      command     = ["CMD", "/usr/local/bin/llmvega", "health"]
      interval    = 15
      timeout     = 6
      retries     = 3
      startPeriod = 30
    }
    # Streams get the gateway's shutdown grace (30 s) to finish.
    stopTimeout      = 45
    logConfiguration = { logDriver = "awslogs", options = merge(local.log_options, { awslogs-stream-prefix = "gateway" }) }
  })])
  tags = local.tags
}

resource "aws_ecs_task_definition" "dashboard" {
  count                    = local.dashboard ? 1 : 0
  family                   = "${var.name}-dashboard"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = 256
  memory                   = 512
  execution_role_arn       = aws_iam_role.execution.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = "ARM64"
  }
  volume { name = "tmp" }

  container_definitions = jsonencode([merge(local.hardened, {
    name         = "dashboard"
    image        = var.dashboard_image
    essential    = true
    portMappings = [{ containerPort = 3000, protocol = "tcp" }]
    # Through the load balancer, which passes the browser's address on.
    environment      = [{ name = "LLMVEGA_API_URL", value = "https://${var.gateway_host}" }]
    mountPoints      = [{ sourceVolume = "tmp", containerPath = "/tmp" }]
    logConfiguration = { logDriver = "awslogs", options = merge(local.log_options, { awslogs-stream-prefix = "dashboard" }) }
  })])
  tags = local.tags

  lifecycle {
    precondition {
      condition     = var.dashboard_image != ""
      error_message = "dashboard_image is needed with dashboard_host."
    }
  }
}

resource "aws_lb" "this" {
  name_prefix                = substr(var.name, 0, 6)
  load_balancer_type         = "application"
  subnets                    = var.public_subnet_ids
  security_groups            = [aws_security_group.alb.id]
  drop_invalid_header_fields = true
  # Streams can be quiet for a long time between tokens.
  idle_timeout               = 600
  enable_deletion_protection = var.deletion_protection
  tags                       = local.tags
}

resource "aws_lb_target_group" "gateway" {
  name_prefix          = "lvgw-"
  port                 = 4000
  protocol             = "HTTP"
  target_type          = "ip"
  vpc_id               = var.vpc_id
  deregistration_delay = 45
  health_check {
    path                = "/readyz"
    interval            = 10
    healthy_threshold   = 2
    unhealthy_threshold = 3
  }
  tags = local.tags
}

resource "aws_lb_target_group" "dashboard" {
  count                = local.dashboard ? 1 : 0
  name_prefix          = "lvdb-"
  port                 = 3000
  protocol             = "HTTP"
  target_type          = "ip"
  vpc_id               = var.vpc_id
  deregistration_delay = 15
  health_check {
    path    = "/login"
    matcher = "200-399"
  }
  tags = local.tags
}

resource "aws_lb_listener" "http" {
  load_balancer_arn = aws_lb.this.arn
  port              = 80
  protocol          = "HTTP"
  default_action {
    type = "redirect"
    redirect {
      port        = "443"
      protocol    = "HTTPS"
      status_code = "HTTP_301"
    }
  }
}

resource "aws_lb_listener" "https" {
  load_balancer_arn = aws_lb.this.arn
  port              = 443
  protocol          = "HTTPS"
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"
  certificate_arn   = var.certificate_arn
  # Only the two host names are answered.
  default_action {
    type = "fixed-response"
    fixed_response {
      content_type = "text/plain"
      message_body = "not found"
      status_code  = "404"
    }
  }
}

resource "aws_lb_listener_rule" "gateway" {
  listener_arn = aws_lb_listener.https.arn
  priority     = 10
  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.gateway.arn
  }
  condition {
    host_header { values = [var.gateway_host] }
  }
}

resource "aws_lb_listener_rule" "dashboard" {
  count        = local.dashboard ? 1 : 0
  listener_arn = aws_lb_listener.https.arn
  priority     = 20
  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.dashboard[0].arn
  }
  condition {
    host_header { values = [var.dashboard_host] }
  }
}

resource "aws_ecs_service" "gateway" {
  name            = "${var.name}-gateway"
  cluster         = aws_ecs_cluster.this.id
  task_definition = aws_ecs_task_definition.gateway.arn
  desired_count   = var.gateway_count
  launch_type     = "FARGATE"
  # A rolling upgrade: new tasks apply their migrations at start while the old ones keep serving
  # (COMPATIBILITY.md), and a release that does not become healthy is rolled back.
  deployment_minimum_healthy_percent = 100
  deployment_maximum_percent         = 200
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }
  health_check_grace_period_seconds = 60
  network_configuration {
    subnets         = var.private_subnet_ids
    security_groups = [aws_security_group.tasks.id]
  }
  load_balancer {
    target_group_arn = aws_lb_target_group.gateway.arn
    container_name   = "gateway"
    container_port   = 4000
  }
  depends_on = [aws_lb_listener_rule.gateway]
  lifecycle { ignore_changes = [desired_count] }
  tags = local.tags
}

resource "aws_ecs_service" "dashboard" {
  count                              = local.dashboard ? 1 : 0
  name                               = "${var.name}-dashboard"
  cluster                            = aws_ecs_cluster.this.id
  task_definition                    = aws_ecs_task_definition.dashboard[0].arn
  desired_count                      = 2
  launch_type                        = "FARGATE"
  deployment_minimum_healthy_percent = 100
  deployment_maximum_percent         = 200
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }
  network_configuration {
    subnets         = var.private_subnet_ids
    security_groups = [aws_security_group.tasks.id]
  }
  load_balancer {
    target_group_arn = aws_lb_target_group.dashboard[0].arn
    container_name   = "dashboard"
    container_port   = 3000
  }
  depends_on = [aws_lb_listener_rule.dashboard]
  tags       = local.tags
}

resource "aws_appautoscaling_target" "gateway" {
  count              = var.gateway_max_count > var.gateway_count ? 1 : 0
  service_namespace  = "ecs"
  resource_id        = "service/${aws_ecs_cluster.this.name}/${aws_ecs_service.gateway.name}"
  scalable_dimension = "ecs:service:DesiredCount"
  min_capacity       = var.gateway_count
  max_capacity       = var.gateway_max_count
}

resource "aws_appautoscaling_policy" "gateway" {
  count              = length(aws_appautoscaling_target.gateway)
  name               = "${var.name}-gateway-cpu"
  policy_type        = "TargetTrackingScaling"
  service_namespace  = aws_appautoscaling_target.gateway[0].service_namespace
  resource_id        = aws_appautoscaling_target.gateway[0].resource_id
  scalable_dimension = aws_appautoscaling_target.gateway[0].scalable_dimension
  target_tracking_scaling_policy_configuration {
    target_value = 60
    predefined_metric_specification {
      predefined_metric_type = "ECSServiceAverageCPUUtilization"
    }
    scale_in_cooldown  = 300
    scale_out_cooldown = 60
  }
}
