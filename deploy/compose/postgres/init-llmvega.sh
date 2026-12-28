#!/bin/sh
# Runs once, when the database is first created: the gateway's own role, which row-level security
# binds (a superuser would skip it), its database, and pgvector in it for vector stores.
set -eu
psql -v ON_ERROR_STOP=1 --username postgres -v password="$LV_DB_PASSWORD" <<'SQL'
CREATE ROLE llmvega LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEROLE PASSWORD :'password';
CREATE DATABASE llmvega OWNER llmvega;
\connect llmvega
CREATE EXTENSION IF NOT EXISTS vector;
SQL
