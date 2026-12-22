# syntax=docker/dockerfile:1
# MCP-переводчик между агентом и slskrd: отдельный образ, чтобы главный
# образ демона оставался без Node (~30 МБ против ~120 МБ).
#
# Сборка (dist и prod-node_modules) делается в CI на amd64: зависимости у нас
# чистый JS, поэтому образ для arm64 собирается без эмуляции npm — QEMU нужен
# только чтобы собрать слои.
FROM node:22-alpine
ENV NODE_ENV=production
WORKDIR /app
COPY package.json ./
COPY node_modules ./node_modules
COPY dist ./dist
USER node
# Ожидает SLSKRD_URL и SLSKRD_API_KEY; транспорт — stdio, поэтому запускать
# с `-i` (docker run -i --rm … slskrd-mcp).
ENTRYPOINT ["node", "dist/index.js"]
