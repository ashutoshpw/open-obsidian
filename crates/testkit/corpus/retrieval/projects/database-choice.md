# Database choice

## Decision
We use Postgres for the main store because of transactional DDL and row level security.

## Rejected
SQLite could not handle concurrent writers from several regions.
