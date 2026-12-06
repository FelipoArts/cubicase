import { t } from "@/i18n";

// ============================================================
// Mensagem de erro das rotas da central que agem sobre um servidor
// ============================================================
// Quando o servidor ainda não está registrado na central, ela responde "Servidor não encontrado." (404). Dito assim,
// o usuário acha que o servidor sumiu. Aqui esse caso vira uma explicação do que está acontecendo e do que fazer.
// Qualquer outro erro mantém a mensagem que a central mandou.
// ============================================================

interface ApiErrorBody {
  code?: string;
  message?: string;
}

/** A central disse que não conhece este servidor? */
export function isServerNotFound(status: number, body: ApiErrorBody | null | undefined): boolean {
  if (body?.code === "SERVER_NOT_FOUND") return true;
  return status === 404 && /servidor n[ãa]o encontrado|server not found/i.test(body?.message ?? "");
}

/** Texto para mostrar ao usuário quando uma rota da central falha. `fallback` é o que usar sem mensagem da central. */
export function centralErrorMessage(status: number, body: ApiErrorBody | null | undefined, fallback: string): string {
  if (isServerNotFound(status, body)) return t("reg.err.notRegistered");
  return body?.message || fallback;
}
