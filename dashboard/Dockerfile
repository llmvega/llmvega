# The dashboard: a Next.js standalone server that serves the admin pages and passes /admin/v1 and
# /auth through to the gateway at LLMVEGA_API_URL. Build from the repository root:
#   docker build -f dashboard/Dockerfile -t llmvega-dashboard .
FROM node:22-slim AS build
WORKDIR /src/dashboard
COPY dashboard/package.json dashboard/package-lock.json dashboard/.npmrc ./
RUN npm ci
COPY dashboard/ ./
ENV NEXT_TELEMETRY_DISABLED=1
RUN npx next build \
 && cp -R .next/static .next/standalone/.next/static \
 && cp server/entry.mjs server/client-address.mjs .next/standalone/

FROM gcr.io/distroless/nodejs22-debian12:nonroot
WORKDIR /app
COPY --from=build /src/dashboard/.next/standalone ./
ENV NODE_ENV=production PORT=3000 HOSTNAME=0.0.0.0 NEXT_TELEMETRY_DISABLED=1
# LLMVEGA_API_URL: where the gateway is, such as http://gateway:4000.
# LLMVEGA_TRUSTED_PROXIES: load balancers in front of the dashboard whose x-forwarded-for to believe.
EXPOSE 3000
USER 65532:65532
# The image has no shell or curl: node itself asks the page.
HEALTHCHECK --interval=15s --timeout=6s --start-period=20s --retries=3 \
    CMD ["/nodejs/bin/node", "-e", "fetch('http://127.0.0.1:3000/login').then(r => process.exit(r.status < 500 ? 0 : 1), () => process.exit(1))"]
CMD ["entry.mjs"]
