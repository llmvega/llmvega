# Test-only RSA key used to sign fake Google service-account JWTs in unit and mock tests.
# It grants access to nothing.

`test-key-fingerprint.txt` is that key's public-key fingerprint as Snowflake shows it (base64 of the
SHA-256 of the DER public key), computed with OpenSSL:
`openssl rsa -in test-service-account-key.pem -pubout -outform DER | openssl dgst -sha256 -binary | openssl enc -base64`.
The same key signs the test Snowflake JWTs and OCI requests.
