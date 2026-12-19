#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.fly/bin:$PATH"

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <tenant_slug> [home_region=iad]"
  exit 1
fi

TENANT_ID="$1"
HOME_REGION="${2:-iad}"
APP_NAME="aegis-l7-dataplane"

if [[ ! "$TENANT_ID" =~ ^[a-z0-9_-]{2,40}$ ]]; then
  echo "Error: tenant_slug must match ^[a-z0-9_-]{2,40}$ (lowercase alphanumeric, - or _)"
  exit 1
fi

NEW_KEY="aegis_live_${TENANT_ID}_$(openssl rand -hex 14)"

echo "[1/3] Reading live AEGIS_TENANTS_JSON from ${APP_NAME}..."
CURRENT_JSON="$(fly ssh console -a "$APP_NAME" -q -C "printenv AEGIS_TENANTS_JSON" | tr -d '\r')"
if [[ -z "$CURRENT_JSON" ]]; then
  CURRENT_JSON="[]"
fi

UPDATED_JSON="$(python3 -c '
import json, sys
arr = json.loads(sys.argv[1])
tid, key, reg = sys.argv[2], sys.argv[3], sys.argv[4]
arr = [t for t in arr if t.get("tenant_id") != tid]
arr.append({
    "tenant_id": tid,
    "api_key": key,
    "home_region": reg,
    "mode": "OBSERVE",
    "stripe_readonly_key": None,
    "stripe_webhook_secret": None,
})
print(json.dumps(arr, separators=(",", ":")))
' "$CURRENT_JSON" "$TENANT_ID" "$NEW_KEY" "$HOME_REGION")"

umask 077
printf '%s\n' "$UPDATED_JSON" > .tenants.fly.local.json

echo "[2/3] Updating Fly secret AEGIS_TENANTS_JSON on ${APP_NAME}..."
fly secrets set -a "$APP_NAME" AEGIS_TENANTS_JSON="$UPDATED_JSON" >/dev/null

echo "[3/3] Verifying live /v1/stats for ${TENANT_ID}..."
STATS="$(curl -fsSL --http2 -H "Authorization: Bearer ${NEW_KEY}" "https://${APP_NAME}.fly.dev/v1/stats")"
echo "Verified: ${STATS}"

cat <<EOF

================================================================================
READY-TO-SEND FOUNDER ONBOARDING REPLY (COPY & PASTE IN <30 SECONDS)
================================================================================
Hey! Here is your 7-day OBSERVE key for ${TENANT_ID} (0 requests blocked — strictly logs concurrent HTTP/2 credit races and leaked upstream API dollars, with a hard 15ms fail-open):

1) Vendor the zero-dependency TypeScript guard (1 file, 0 NPM packages):
   curl -fsSL https://aegis-l7-playground.fly.dev/source/next-guard.ts -o src/lib/aegis-guard.ts

2) Add to your .env:
   AEGIS_URL="https://aegis-l7-dataplane.fly.dev"
   AEGIS_API_KEY="${NEW_KEY}"

3) Wrap one generation route (e.g. app/api/generate/route.ts):
   import { withAegisGuard } from "@/lib/aegis-guard";

   export const POST = withAegisGuard({
     aegisUrl: process.env.AEGIS_URL!,
     apiKey: process.env.AEGIS_API_KEY!,
     routeId: "/api/generate",
     domain: "AI_GEN",
     estimatedMicrosUsd: 500_000, // adjust to your ~$ cost per call ($0.50 = 500_000)
     timeoutMs: 45,               // strict fail-open
     resolveActorId: async (req) => (await auth(req))?.userId,
   }, handler);

4) Check your live shadow audit counter anytime:
   curl -s -H "Authorization: Bearer ${NEW_KEY}" https://aegis-l7-dataplane.fly.dev/v1/stats
================================================================================
EOF
