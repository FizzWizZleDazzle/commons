{{/* The release name, with "-commons" added unless it already says commons. */}}
{{- define "commons.name" -}}
{{- if contains "commons" .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-commons" .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "commons.labels" -}}
app.kubernetes.io/name: commons
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "commons.selector" -}}
app.kubernetes.io/name: commons
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/* Postgres password: explicit value, else the one already stored, else random. */}}
{{- define "commons.pgPassword" -}}
{{- if .Values.postgres.password -}}
{{- .Values.postgres.password -}}
{{- else -}}
{{- $existing := lookup "v1" "Secret" .Release.Namespace (printf "%s-db" (include "commons.name" .)) -}}
{{- if and $existing (index $existing.data "password") -}}
{{- index $existing.data "password" | b64dec -}}
{{- else -}}
{{- randAlphaNum 32 -}}
{{- end -}}
{{- end -}}
{{- end -}}
