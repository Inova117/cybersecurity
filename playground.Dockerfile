FROM node:22-bookworm-slim
WORKDIR /app
COPY packages/next-guard ./packages/next-guard
COPY scripts/aegis-audit-h2.mjs ./scripts/aegis-audit-h2.mjs
COPY playground ./playground
EXPOSE 8080
CMD ["node", "playground/server.mjs"]
