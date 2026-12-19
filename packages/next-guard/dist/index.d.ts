export type AegisDomain = "LEDGER" | "PROMO" | "AI_GEN";
export type AegisTier = "ANON" | "MICRO_PAID" | "VIP";
export type AegisMode = "OBSERVE" | "ENFORCE";

export interface DecideVerdict {
  allow: boolean;
  mode: AegisMode;
  verdict_code: string;
  tier: AegisTier;
  lease_token: number;
  latency_us: number;
  fail_open?: boolean;
}

export interface AegisRouteContext {
  waitUntil?: (promise: Promise<unknown>) => void;
  aegis?: DecideVerdict;
  [key: string]: unknown;
}

export type NextRouteHandler<TReq extends Request = Request> = (
  req: TReq,
  ctx?: AegisRouteContext
) => Response | Promise<Response>;

export interface PreCheckoutIpOptions {
  trustedProxyHops?: number;
}

export interface AegisGuardOptions<TReq extends Request = Request> {
  aegisUrl: string;
  apiKey: string;
  routeId: string;
  domain: AegisDomain;
  resolveActorId: (req: TReq) => string | null | undefined | Promise<string | null | undefined>;
  resolveStripeCustomerId?: (req: TReq) => string | undefined | Promise<string | undefined>;
  estimatedMicrosUsd: number | ((req: TReq) => number | Promise<number>);
  leaseTtlMs?: number;
  timeoutMs?: number;
  maxInspectBytes?: number;
  streaming?: boolean;
  resolveActualMicrosUsd?: (res: Response, estimated: number) => number;
  onFailOpen?: (reason: unknown, routeId: string) => void;
}

export declare function normalizeIpToSubnetKey(rawInput: string): string | null;

export declare function resolvePreCheckoutActorId(
  req: Request,
  opts?: PreCheckoutIpOptions
): string | null;

export declare function withAegisGuard<TReq extends Request = Request>(
  options: AegisGuardOptions<TReq>,
  handler: NextRouteHandler<TReq>
): NextRouteHandler<TReq>;
