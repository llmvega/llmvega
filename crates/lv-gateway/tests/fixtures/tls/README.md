Test-only certificates for `tests/tls.rs`. They protect nothing.

- `ca.pem` is the authority. Its key was thrown away after signing.
- `server-a` and `server-b` are for `localhost` and `127.0.0.1`.
- `client` is a client certificate.

All of them are valid for 100 years.
