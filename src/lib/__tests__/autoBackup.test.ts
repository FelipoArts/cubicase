import { beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const pushDiagnosticMock = vi.fn();
vi.mock("@/app/diagnostics", () => ({
  pushDiagnostic: (...args: unknown[]) => pushDiagnosticMock(...args),
}));

// getBackupsDir de verdade faria I/O (documentDir + join) — mockado aqui pra
// um caminho determinístico e fácil de conferir nas asserções abaixo.
vi.mock("@/lib/server", () => ({
  getBackupsDir: (name: string) => Promise.resolve(`/fake/backups/${name}`),
}));

// Importado depois dos mocks acima (autoBackup.ts importa invoke/pushDiagnostic no topo).
const { maybeBackupWorld, waitForPendingBackup, pushAutoBackupSettings, reportAutoBackupEvent, removalNeedsBackup, shouldSkipBeforeMods, BEFORE_MODS_WINDOW_MS } = await import("@/lib/autoBackup");

// Cada teste usa um serverDir próprio: o módulo guarda estado (último mtime
// já salvo, "backup em andamento") em Maps no nível do módulo, que persistem
// entre testes deste arquivo — paths distintos evitam um teste contaminar o
// outro sem precisar resetar módulos a cada `it`.
let counter = 0;
function freshDir(): string {
  counter += 1;
  return `/fake/server-${counter}`;
}

// Nome "Do servidor" derivado do dir de teste, só pra ter algo estável pra
// passar como `serverName` (agora usado por maybeBackupWorld pra achar a
// pasta de backups via getBackupsDir, mockado acima) e montar a mesma
// expectativa de `backupsDir` nas asserções.
function nameFor(dir: string): string {
  return dir.split("/").pop()!;
}
function backupsDirFor(dir: string): string {
  return `/fake/backups/${nameFor(dir)}`;
}

function mockInvokeImpl(handlers: Record<string, (args: unknown) => unknown>) {
  invokeMock.mockImplementation((cmd: string, args: unknown) => {
    const handler = handlers[cmd];
    if (!handler) throw new Error(`comando não mockado: ${cmd}`);
    return Promise.resolve(handler(args));
  });
}

beforeEach(() => {
  invokeMock.mockReset();
  pushDiagnosticMock.mockReset();
});

describe("maybeBackupWorld", () => {
  it("não faz nada quando o backup automático está desabilitado", async () => {
    const dir = freshDir();
    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: false, retentionCount: 10 });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("não faz nada sem serverDir", async () => {
    await maybeBackupWorld("", "", "stop", { enabled: true, retentionCount: 10 });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("pula o backup quando o mundo ainda não existe (world_last_modified null)", async () => {
    const dir = freshDir();
    mockInvokeImpl({ world_last_modified: () => null });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });

    expect(invokeMock).toHaveBeenCalledWith("world_last_modified", { serverDir: dir });
    expect(invokeMock).not.toHaveBeenCalledWith("backup_world", expect.anything());
  });

  it("faz backup e avisa (info) quando dá certo", async () => {
    const dir = freshDir();
    mockInvokeImpl({
      world_last_modified: () => "2026-01-01T00:00:00Z",
      backup_world: () => ({ file_name: "world_x.zip", size_bytes: 100, created_at: "2026-01-01T00:00:00Z" }),
      list_world_backups: () => [],
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });

    expect(invokeMock).toHaveBeenCalledWith("backup_world", { serverDir: dir, backupsDir: backupsDirFor(dir) });
    expect(pushDiagnosticMock).toHaveBeenCalledWith(expect.objectContaining({ level: "info" }));
  });

  it("pula backup repetido quando nada mudou desde o último (mesmo mtime)", async () => {
    const dir = freshDir();
    mockInvokeImpl({
      world_last_modified: () => "2026-01-01T00:00:00Z",
      backup_world: () => ({ file_name: "world_x.zip", size_bytes: 100, created_at: "2026-01-01T00:00:00Z" }),
      list_world_backups: () => [],
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });
    invokeMock.mockClear();

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });
    expect(invokeMock).toHaveBeenCalledWith("world_last_modified", { serverDir: dir });
    expect(invokeMock).not.toHaveBeenCalledWith("backup_world", expect.anything());
  });

  it("sempre tenta backup em caso de crash, mesmo com o mesmo mtime", async () => {
    const dir = freshDir();
    mockInvokeImpl({
      world_last_modified: () => "2026-01-01T00:00:00Z",
      backup_world: () => ({ file_name: "world_x.zip", size_bytes: 100, created_at: "2026-01-01T00:00:00Z" }),
      list_world_backups: () => [],
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });
    invokeMock.mockClear();

    await maybeBackupWorld(dir, nameFor(dir), "crash", { enabled: true, retentionCount: 10 });
    expect(invokeMock).toHaveBeenCalledWith("backup_world", { serverDir: dir, backupsDir: backupsDirFor(dir) });
  });

  it("avisa (warning) e não poda backups quando backup_world falha", async () => {
    const dir = freshDir();
    mockInvokeImpl({
      world_last_modified: () => "2026-01-01T00:00:00Z",
      backup_world: () => {
        throw new Error("disco cheio");
      },
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });

    expect(pushDiagnosticMock).toHaveBeenCalledWith(expect.objectContaining({ level: "warning" }));
    expect(invokeMock).not.toHaveBeenCalledWith("list_world_backups", expect.anything());
  });

  it("poda backups além do limite de retenção após um backup bem-sucedido", async () => {
    const dir = freshDir();
    const existingBackups = Array.from({ length: 5 }, (_, i) => ({
      file_name: `world_${i}.zip`,
      size_bytes: 10,
      created_at: `2026-01-0${i + 1}T00:00:00Z`,
    }));
    mockInvokeImpl({
      world_last_modified: () => "2026-01-06T00:00:00Z",
      backup_world: () => ({ file_name: "world_novo.zip", size_bytes: 10, created_at: "2026-01-06T00:00:00Z" }),
      list_world_backups: () => existingBackups,
      delete_world_backup: () => undefined,
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 3 });

    // Mantém os 3 primeiros (mais novos, já vem ordenado assim do backend),
    // apaga os 2 excedentes.
    expect(invokeMock).toHaveBeenCalledWith("delete_world_backup", { backupsDir: backupsDirFor(dir), fileName: "world_3.zip" });
    expect(invokeMock).toHaveBeenCalledWith("delete_world_backup", { backupsDir: backupsDirFor(dir), fileName: "world_4.zip" });
    expect(invokeMock).not.toHaveBeenCalledWith("delete_world_backup", { backupsDir: backupsDirFor(dir), fileName: "world_0.zip" });
  });

  it("retentionCount <= 0 desativa a poda (não apaga nada)", async () => {
    const dir = freshDir();
    mockInvokeImpl({
      world_last_modified: () => "2026-01-01T00:00:00Z",
      backup_world: () => ({ file_name: "world_novo.zip", size_bytes: 10, created_at: "2026-01-01T00:00:00Z" }),
    });

    await maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 0 });
    expect(invokeMock).not.toHaveBeenCalledWith("list_world_backups", expect.anything());
  });

  it("não roda dois backups do mesmo servidor em paralelo (guarda inFlight)", async () => {
    const dir = freshDir();
    let resolveWorldLastModified: (v: string) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "world_last_modified") {
        return new Promise((resolve) => {
          resolveWorldLastModified = resolve;
        });
      }
      return Promise.resolve(undefined);
    });

    const first = maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });
    const second = maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });

    // A 2ª chamada deveria ter voltado sem sequer chamar invoke, já que a 1ª
    // ainda está "em voo" (esperando world_last_modified resolver).
    expect(invokeMock).toHaveBeenCalledTimes(1);

    resolveWorldLastModified!(null as unknown as string);
    await Promise.all([first, second]);
  });
});

describe("waitForPendingBackup", () => {
  it("resolve na hora quando não há backup em andamento para o serverDir", async () => {
    const dir = freshDir();
    // Nada em voo no app e o Rust também não está fazendo backup.
    mockInvokeImpl({ auto_backup_busy: () => false });
    await expect(waitForPendingBackup(dir)).resolves.toBeUndefined();
  });

  it("espera o backup automático do Rust (parar/crash/segurança) terminar", async () => {
    const dir = freshDir();
    const answers = [true, true, false];
    mockInvokeImpl({ auto_backup_busy: () => answers.shift() });
    await waitForPendingBackup(dir);
    expect(answers).toEqual([]); // perguntou até o Rust dizer que acabou
    expect(invokeMock).toHaveBeenCalledTimes(3);
  });

  it("não trava a ação se o comando do Rust falhar", async () => {
    const dir = freshDir();
    invokeMock.mockImplementation(() => Promise.reject(new Error("sem backend")));
    await expect(waitForPendingBackup(dir)).resolves.toBeUndefined();
  });

  it("só resolve depois que o backup em andamento termina — usado por renameServer antes de mexer na pasta", async () => {
    const dir = freshDir();
    let resolveWorldLastModified: (v: string | null) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "world_last_modified") {
        return new Promise((resolve) => { resolveWorldLastModified = resolve; });
      }
      return Promise.resolve(undefined);
    });

    const backupPromise = maybeBackupWorld(dir, nameFor(dir), "stop", { enabled: true, retentionCount: 10 });

    let waiterSettled = false;
    const waiter = waitForPendingBackup(dir).then(() => { waiterSettled = true; });

    // Enquanto o backup ainda não terminou (world_last_modified nunca resolveu),
    // quem está esperando não pode ter destravado.
    await Promise.resolve();
    await Promise.resolve();
    expect(waiterSettled).toBe(false);

    resolveWorldLastModified!(null); // mundo "não existe" — maybeBackupWorld termina rápido
    await backupPromise;
    await waiter;
    expect(waiterSettled).toBe(true);
  });
});

describe("backup antes de remover mods", () => {
  it("só precisa de backup se algum mod ativo não for só de cliente", () => {
    expect(removalNeedsBackup([])).toBe(false);
    expect(removalNeedsBackup([{ enabled: false, clientOnly: false }])).toBe(false);
    expect(removalNeedsBackup([{ enabled: true, clientOnly: true }])).toBe(false);
    expect(removalNeedsBackup([{ enabled: true, clientOnly: true }, { enabled: true, clientOnly: false }])).toBe(true);
  });

  it("a janela de 15 minutos pula o segundo backup e libera depois", () => {
    expect(shouldSkipBeforeMods(undefined, 1000)).toBe(false);
    expect(shouldSkipBeforeMods(1000, 1000 + BEFORE_MODS_WINDOW_MS - 1)).toBe(true);
    expect(shouldSkipBeforeMods(1000, 1000 + BEFORE_MODS_WINDOW_MS)).toBe(false);
  });

  it("vários mods removidos em seguida geram um backup só", async () => {
    const dir = freshDir();
    let mtime = 0;
    mockInvokeImpl({
      world_last_modified: () => `2026-01-01T00:00:0${mtime++}Z`,
      backup_world: () => ({ file_name: "w.zip", size_bytes: 1, created_at: "x" }),
      list_world_backups: () => [],
    });
    const opts = { enabled: true, retentionCount: 10 };
    await maybeBackupWorld(dir, nameFor(dir), "before-mods", opts);
    await maybeBackupWorld(dir, nameFor(dir), "before-mods", opts);
    await maybeBackupWorld(dir, nameFor(dir), "before-mods", opts);
    const calls = invokeMock.mock.calls.filter((c) => c[0] === "backup_world");
    expect(calls).toHaveLength(1);
  });
});

describe("backup automático feito pelo Rust", () => {
  it("copia as preferências para o Rust (inteiros, nunca negativos)", async () => {
    mockInvokeImpl({ set_auto_backup_settings: () => undefined });
    await pushAutoBackupSettings({ autoBackupEnabled: false, backupRetentionCount: 7.9, backupSafetyNetIntervalHours: -2 });
    expect(invokeMock).toHaveBeenCalledWith("set_auto_backup_settings", { enabled: false, retentionCount: 7, safetyNetHours: 0 });
  });

  it("avisa quando o backup terminou (diagnóstico informativo) e ignora o começo", async () => {
    await reportAutoBackupEvent({ state: "started", serverName: "Mundo", reason: "stop" });
    expect(pushDiagnosticMock).not.toHaveBeenCalled();
    await reportAutoBackupEvent({ state: "finished", serverName: "Mundo", reason: "crash" });
    expect(pushDiagnosticMock).toHaveBeenCalledTimes(1);
    expect(pushDiagnosticMock.mock.calls[0][0]).toMatchObject({ level: "info" });
  });

  it("avisa quando falhou (diagnóstico de aviso, não de erro)", async () => {
    await reportAutoBackupEvent({ state: "failed", serverName: "Mundo", reason: "safety-net", error: "disco cheio" });
    expect(pushDiagnosticMock).toHaveBeenCalledTimes(1);
    expect(pushDiagnosticMock.mock.calls[0][0]).toMatchObject({ level: "warning" });
  });
});
