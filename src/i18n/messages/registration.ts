import { defineMessages } from "./define";

// Registro do servidor na central (src/lib/serverRegistration.ts, apiErrors.ts) e os avisos nas Configurações.
export default defineMessages({
  "pt-BR": {
    "reg.err.offline": "Sem conexão com os servidores do Cubicase. Na primeira vez, o servidor precisa ser registrado lá, e isso exige internet. Conecte-se e tente de novo.",
    "reg.err.rejected": "Os servidores do Cubicase não aceitaram registrar este servidor: {error}",
    "reg.err.notRegistered": "Este servidor ainda não está registrado nos servidores do Cubicase, e isso é preciso para esta opção. O Cubicase o registra sozinho quando há internet; abra as Configurações conectado ou ligue o servidor uma vez.",
    "reg.notice.checking": "Conferindo o registro do servidor...",
    "reg.notice.title": "Algumas opções ainda não estão disponíveis",
    "reg.notice.options": "Link de convite personalizado, endereço no Minecraft, ícone, aparência e Discord moram nos servidores do Cubicase e precisam que este servidor esteja registrado lá.",
    "reg.notice.retry": "Tentar de novo",
    "reg.card.unavailable": "Indisponível por enquanto: {reason}",
  },
  en: {
    "reg.err.offline": "No connection to the Cubicase servers. The first time, the server has to be registered there, which needs internet. Connect and try again.",
    "reg.err.rejected": "The Cubicase servers didn't accept registering this server: {error}",
    "reg.err.notRegistered": "This server isn't registered on the Cubicase servers yet, and this option needs it. Cubicase registers it on its own when there's internet; open Settings while connected, or start the server once.",
    "reg.notice.checking": "Checking the server's registration...",
    "reg.notice.title": "Some options aren't available yet",
    "reg.notice.options": "Custom invite link, Minecraft address, icon, look and Discord live on the Cubicase servers and need this server to be registered there.",
    "reg.notice.retry": "Try again",
    "reg.card.unavailable": "Unavailable for now: {reason}",
  },
});
