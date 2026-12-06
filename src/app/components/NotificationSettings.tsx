"use client";

import { useState } from "react";
import { Bell } from "lucide-react";
import { useAppStore } from "@/app/store";
import { Switch } from "@/app/components/Switch";
import { useT, type TKey } from "@/i18n";
import { NOTIFICATION_CATEGORIES, type NotificationCategory, type NotificationGroup } from "@/lib/notificationPrefs";
import { sendTestNotification } from "@/lib/notifications";

// ============================================================
// NotificationSettings — Configurações > Notificações
// ============================================================
// Um interruptor geral e um por tipo de aviso, em três grupos (quando hospeda, quando joga, opcionais). Grava direto
// na store a cada clique, como o resto das configurações.
// ============================================================

const GROUPS: { id: NotificationGroup; titleKey: TKey }[] = [
  { id: "host", titleKey: "settings.notifications.group.host" },
  { id: "guest", titleKey: "settings.notifications.group.guest" },
  { id: "extra", titleKey: "settings.notifications.group.extra" },
];

export function NotificationSettings() {
  const { t } = useT();
  const prefs = useAppStore((s) => s.notificationPrefs);
  const setPrefs = useAppStore((s) => s.setNotificationPrefs);
  const [testSent, setTestSent] = useState(false);

  const toggleCategory = (id: NotificationCategory) =>
    setPrefs({ ...prefs, categories: { ...prefs.categories, [id]: !prefs.categories[id] } });

  const sendTest = async () => {
    await sendTestNotification();
    setTestSent(true);
  };

  return (
    <div className="space-y-5">
      <section className="bg-theme-muted border border-theme-card rounded-2xl p-4 space-y-3">
        <div className="flex items-start justify-between gap-4">
          <div className="min-w-0">
            <h5 className="text-sm font-bold text-theme-primary flex items-center gap-2"><Bell className="w-4 h-4 text-indigo-600" />{t("settings.notifications.master.title")}</h5>
            <p className="text-xs text-theme-secondary mt-1">{t("settings.notifications.master.hint")}</p>
          </div>
          <Switch checked={prefs.enabled} onChange={() => setPrefs({ ...prefs, enabled: !prefs.enabled })} title={t("settings.notifications.master.title")} />
        </div>
        <button
          type="button"
          onClick={() => void sendTest()}
          className="text-xs font-semibold text-theme-secondary hover:text-theme-primary underline underline-offset-2 cursor-pointer"
        >
          {t("settings.notifications.test")}
        </button>
        {testSent && <p className="text-xs text-theme-secondary">{t("settings.notifications.testSent")}</p>}
      </section>

      {GROUPS.map((group) => (
        <section key={group.id} className={prefs.enabled ? "space-y-2" : "space-y-2 opacity-50"}>
          <h5 className="text-xs font-bold uppercase tracking-wider text-theme-secondary">{t(group.titleKey)}</h5>
          {group.id === "extra" && <p className="text-xs text-theme-secondary">{t("settings.notifications.extraHint")}</p>}
          <ul className="divide-y divide-[var(--card-border)] border border-theme-card rounded-2xl px-4">
            {NOTIFICATION_CATEGORIES.filter((c) => c.group === group.id).map((c) => (
              <li key={c.id} className="py-3 flex items-center justify-between gap-4">
                <div className="min-w-0">
                  <p className="text-sm font-semibold text-theme-primary">{t(`settings.notifications.cat.${c.id}.title` as TKey)}</p>
                  <p className="text-xs text-theme-secondary">{t(`settings.notifications.cat.${c.id}.hint` as TKey)}</p>
                </div>
                <Switch
                  checked={prefs.categories[c.id]}
                  onChange={() => toggleCategory(c.id)}
                  disabled={!prefs.enabled}
                  title={t(`settings.notifications.cat.${c.id}.title` as TKey)}
                />
              </li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}
