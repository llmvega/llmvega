output "load_balancer_dns_name" {
  description = "Point gateway_host and dashboard_host here (a CNAME, or a Route 53 alias)."
  value       = aws_lb.this.dns_name
}

output "load_balancer_zone_id" {
  description = "For a Route 53 alias record."
  value       = aws_lb.this.zone_id
}

output "api_url" {
  value = "https://${var.gateway_host}"
}

output "dashboard_url" {
  value = local.dashboard ? "https://${var.dashboard_host}" : null
}

output "secret_arn" {
  description = "LLMVega's keys and connection URLs. Back up LV_KEY_PEPPER and LV_SECRETS_KEY apart from the database (BACKUPS.md)."
  value       = aws_secretsmanager_secret.this.arn
}

output "database_address" {
  value = aws_db_instance.this.address
}

output "config_location" {
  value = "s3://${aws_s3_bucket.config.id}/${aws_s3_object.config.key}"
}

output "cluster_name" {
  value = aws_ecs_cluster.this.name
}

output "gateway_service_name" {
  value = aws_ecs_service.gateway.name
}

output "task_role_arn" {
  description = "The gateway's role: give it what its providers need (such as Bedrock), or use task_role_policy_arns."
  value       = aws_iam_role.task.arn
}

output "setup_owner_command" {
  description = "Runs the gateway once to invite the first owner (replace the address); the link is printed to the task's log, in log_group."
  value = join(" ", [
    "aws ecs run-task --region ${local.region} --cluster ${aws_ecs_cluster.this.name}",
    "--task-definition ${aws_ecs_task_definition.gateway.family} --launch-type FARGATE",
    "--network-configuration 'awsvpcConfiguration={subnets=[${join(",", var.private_subnet_ids)}],securityGroups=[${aws_security_group.tasks.id}]}'",
    "--overrides '{\"containerOverrides\":[{\"name\":\"gateway\",\"command\":[\"setup\",\"owner\",\"--email\",\"you@example.com\"]}]}'",
  ])
}

output "log_group" {
  value = aws_cloudwatch_log_group.this.name
}
