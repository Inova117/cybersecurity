FROM node:22-bookworm-slim
WORKDIR /app
COPY site ./site
COPY brand ./brand
EXPOSE 8080
CMD ["node", "site/server.mjs"]
