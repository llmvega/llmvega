{{- define "llmvega.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "llmvega.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "llmvega.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/name: {{ include "llmvega.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/* Selector labels for one component: pass (dict "root" $ "component" "gateway"). */}}
{{- define "llmvega.selector" -}}
app.kubernetes.io/name: {{ include "llmvega.name" .root }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end }}

{{- define "llmvega.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "llmvega.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* repository:tag, or repository@digest: pass an image block and the root. */}}
{{- define "llmvega.image" -}}
{{- if .image.digest -}}
{{ .image.repository }}@{{ .image.digest }}
{{- else -}}
{{ .image.repository }}:{{ default .root.Chart.AppVersion .image.tag }}
{{- end -}}
{{- end }}

{{- define "llmvega.secretName" -}}
{{- if .Values.secret.existingSecret }}
{{- .Values.secret.existingSecret }}
{{- else if .Values.secret.values }}
{{- include "llmvega.fullname" . }}
{{- else }}
{{- fail "set secret.existingSecret (or secret.values): the gateway's keys come from a Secret" }}
{{- end }}
{{- end }}

{{/* The gateway's configuration file, with what the chart decides laid over the given one. */}}
{{- define "llmvega.config" -}}
{{- $config := deepCopy .Values.config }}
{{- $server := merge (dict "host" "0.0.0.0" "port" (int .Values.gateway.port) "shutdown_grace_secs" (int .Values.gateway.shutdownGraceSeconds)) (default dict $config.server) }}
{{- $_ := set $server "host" "0.0.0.0" }}
{{- $_ := set $server "port" (int .Values.gateway.port) }}
{{- $_ := set $config "server" $server }}
{{- if and .Values.migrations.enabled $config.database }}
{{- $database := deepCopy $config.database }}
{{- $_ := set $database "auto_migrate" false }}
{{- $_ := set $config "database" $database }}
{{- end }}
{{- toYaml $config }}
{{- end }}

{{/* What the gateway and the migrations Job share: the Secret's variables, and `env`. */}}
{{- define "llmvega.env" -}}
envFrom:
  - secretRef:
      name: {{ include "llmvega.secretName" . }}
{{- with .Values.env }}
env:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end }}
