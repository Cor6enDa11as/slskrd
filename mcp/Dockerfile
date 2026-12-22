# syntax=docker/dockerfile:1
# MCP-переводчик между агентом и slskrd: отдельный образ, чтобы главный
# образ демона оставался без Node (~30 МБ против ~120 МБ).
FROM node:22-alpine AS build
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY tsconfig.json ./
COPY src ./src
RUN npm run build && npm prune --omit=dev

FROM node:22-alpine
ENV NODE_ENV=production
WORKDIR /app
COPY --from=build /app/package.json ./
COPY --from=build /app/node_modules ./node_modules
COPY --from=build /app/dist ./dist
USER node
# Ожидает SLSKRD_URL и SLSKRD_API_KEY; транспорт — stdio, поэтому запускать
# с `-i` (docker run -i --rm … slskrd-mcp).
ENTRYPOINT ["node", "dist/index.js"]
