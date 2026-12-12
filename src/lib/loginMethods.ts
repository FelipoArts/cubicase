// ============================================================
// Formas de entrar da conta (Google, Discord, e-mail), para a tela Conta
// ============================================================
// Funções puras (sem rede): a partir das identidades que o Supabase devolve, monta o que a tela mostra. Vincular e
// desvincular de verdade ficam em auth.ts.
// ============================================================

export type LoginProvider = "google" | "discord" | "email";

/** Os que dá para vincular pelo app (o e-mail se define pela senha, em outro lugar da tela). */
export const LINKABLE_PROVIDERS: ReadonlyArray<"google" | "discord"> = ["google", "discord"];

export interface IdentityLike {
  provider: string;
  identity_data?: Record<string, unknown> | null;
}

export interface MethodRow {
  provider: LoginProvider;
  linked: boolean;
  /** Como a identidade aparece (e-mail ou nome), quando o provedor informou. */
  label: string | null;
  /** Dá para desvincular sem deixar a conta sem nenhuma forma de entrar. */
  canUnlink: boolean;
}

function str(v: unknown): string | null {
  return typeof v === "string" && v.trim() ? v.trim() : null;
}

/** O melhor texto para identificar a identidade: e-mail ou nome público. Nunca o identificador interno. */
export function identityLabel(identity: IdentityLike): string | null {
  const d = identity.identity_data ?? {};
  const claims = (d.custom_claims && typeof d.custom_claims === "object" ? d.custom_claims : {}) as Record<string, unknown>;
  if (identity.provider === "discord") return str(claims.global_name) ?? str(d.full_name) ?? str(d.name) ?? str(d.email);
  return str(d.email) ?? str(d.full_name) ?? str(d.name);
}

export type MethodErrorKind = "conflict" | "single" | "session" | "rate" | "provider" | "offline" | "gone" | "other";

/**
 * Sorteia a explicação certa para uma falha de vincular/desvincular. Os códigos são os do Supabase (error.code):
 * - email_conflict_identity_not_deletable: a conta passaria a usar o e-mail do OUTRO login, que já é de outra conta;
 * - single_identity_not_deletable: é a única forma de entrar;
 * - sessão vencida, limite de tentativas, provedor desligado, sem internet, identidade que já não existe.
 * Qualquer outra coisa cai em "other" e mostra o texto original.
 */
export function methodErrorKind(err: unknown): MethodErrorKind {
  const e = err as { code?: unknown; message?: unknown; name?: unknown } | null;
  const code = typeof e?.code === "string" ? e.code : "";
  const msg = typeof e?.message === "string" ? e.message : "";
  if (code === "email_conflict_identity_not_deletable" || /email conflict/i.test(msg)) return "conflict";
  if (code === "single_identity_not_deletable") return "single";
  if (["session_not_found", "session_expired", "refresh_token_not_found", "refresh_token_already_used", "bad_jwt", "no_authorization", "user_not_found"].includes(code) || /auth session missing/i.test(msg)) return "session";
  if (code === "over_request_rate_limit" || code === "over_email_send_rate_limit") return "rate";
  if (["provider_disabled", "oauth_provider_not_supported", "manual_linking_disabled"].includes(code)) return "provider";
  if (code === "identity_not_found") return "gone";
  if (e?.name === "AuthRetryableFetchError" || /failed to fetch|network|load failed/i.test(msg)) return "offline";
  return "other";
}

export function isEmailConflictError(err: unknown): boolean {
  return methodErrorKind(err) === "conflict";
}

export function buildMethodRows(identities: IdentityLike[]): MethodRow[] {
  const rows: MethodRow[] = LINKABLE_PROVIDERS.map((provider) => {
    const found = identities.find((i) => i.provider === provider);
    return { provider, linked: !!found, label: found ? identityLabel(found) : null, canUnlink: !!found && identities.length > 1 };
  });
  const email = identities.find((i) => i.provider === "email");
  if (email) rows.push({ provider: "email", linked: true, label: identityLabel(email), canUnlink: identities.length > 1 });
  return rows;
}
