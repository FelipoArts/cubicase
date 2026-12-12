import { describe, expect, it } from "vitest";
import { buildMethodRows, identityLabel, isEmailConflictError, methodErrorKind } from "@/lib/loginMethods";

const google = { provider: "google", identity_data: { email: "a@exemplo.com", full_name: "Ana" } };
const discord = { provider: "discord", identity_data: { email: "a@exemplo.com", custom_claims: { global_name: "Ana#Nick" } } };

describe("formas de entrar", () => {
  it("com só uma forma de entrar, não dá para desvincular (a conta ficaria sem login)", () => {
    const rows = buildMethodRows([google]);
    expect(rows.find((r) => r.provider === "google")).toMatchObject({ linked: true, canUnlink: false, label: "a@exemplo.com" });
    expect(rows.find((r) => r.provider === "discord")).toMatchObject({ linked: false, canUnlink: false, label: null });
  });

  it("com duas, qualquer uma pode ser desvinculada", () => {
    const rows = buildMethodRows([google, discord]);
    expect(rows.filter((r) => r.linked).every((r) => r.canUnlink)).toBe(true);
  });

  it("o Discord aparece pelo nome público e o Google pelo e-mail; nunca pelo identificador interno", () => {
    expect(identityLabel(discord)).toBe("Ana#Nick");
    expect(identityLabel(google)).toBe("a@exemplo.com");
    expect(identityLabel({ provider: "discord", identity_data: { sub: "123456" } })).toBeNull();
  });

  it("e-mail e senha só aparece quando a conta tem essa identidade", () => {
    expect(buildMethodRows([google]).some((r) => r.provider === "email")).toBe(false);
    expect(buildMethodRows([google, { provider: "email", identity_data: { email: "a@exemplo.com" } }]).some((r) => r.provider === "email")).toBe(true);
  });

  it("reconhece a recusa do Supabase por conflito de e-mail (pelo código ou pela mensagem)", () => {
    expect(isEmailConflictError({ code: "email_conflict_identity_not_deletable", message: "x" })).toBe(true);
    expect(isEmailConflictError(new Error("Unable to unlink identity due to email conflict"))).toBe(true);
    expect(isEmailConflictError(new Error("network"))).toBe(false);
    expect(isEmailConflictError(null)).toBe(false);
  });

  it("sorteia a explicação certa para cada falha conhecida e deixa o resto como 'other'", () => {
    expect(methodErrorKind({ code: "single_identity_not_deletable" })).toBe("single");
    expect(methodErrorKind({ code: "session_not_found" })).toBe("session");
    expect(methodErrorKind(new Error("Auth session missing!"))).toBe("session");
    expect(methodErrorKind({ code: "over_request_rate_limit" })).toBe("rate");
    expect(methodErrorKind({ code: "manual_linking_disabled" })).toBe("provider");
    expect(methodErrorKind({ code: "identity_not_found" })).toBe("gone");
    expect(methodErrorKind({ name: "AuthRetryableFetchError", message: "x" })).toBe("offline");
    expect(methodErrorKind(new Error("Failed to fetch"))).toBe("offline");
    expect(methodErrorKind({ code: "unexpected_failure", message: "algo" })).toBe("other");
  });
});
