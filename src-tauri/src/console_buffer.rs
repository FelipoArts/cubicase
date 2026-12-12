//! Últimas linhas do console do servidor Minecraft, guardadas no Rust (fase 2, passo 2 de plans/tray-leve-plan.md).
//!
//! Hoje o histórico do console vive só na interface. Enquanto a janela estiver escondida o evento `minecraft-log` ainda
//! chega, mas na fase 3 a janela é DESTRUÍDA no tray: as linhas que o servidor escrever nesse meio-tempo se perderiam.
//! Aqui o Rust guarda as últimas linhas com um número de ordem (`seq`, só cresce) e a interface, ao voltar, pede "tudo
//! depois do número que eu já vi" (`get_console_since`).
//!
//! Importante (ver o comentário longo em panel_agent.rs): NÃO se escuta o evento `minecraft-log` aqui. Quem emite a
//! linha chama `emit` deste módulo, que guarda e emite — sem listener, sem risco de travar a thread que lê o console.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Mesmo limite de linhas que a interface guarda por servidor.
const MAX_LINES: usize = 500;
/// Mesmo limite por linha da interface (uma saída gigante sem quebra estouraria a memória).
const MAX_LINE_CHARS: usize = 4000;
/// Teto de memória do buffer inteiro.
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ConsoleLine {
    pub seq: u64,
    pub line: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleChunk {
    /// Linhas com `seq` maior que o pedido, da mais antiga para a mais nova.
    pub lines: Vec<ConsoleLine>,
    /// Número da última linha já registrada (a interface guarda este valor).
    pub last_seq: u64,
    /// Algumas linhas entre o pedido e `lines` já saíram do buffer (ficaram para trás).
    pub gap: bool,
    /// O pedido é de um número que este processo nunca chegou a usar (o app foi reiniciado): não há o que repor.
    pub reset: bool,
}

pub struct Buffer {
    next_seq: u64,
    lines: VecDeque<ConsoleLine>,
    bytes: usize,
}

impl Buffer {
    pub const fn new() -> Self {
        Self { next_seq: 1, lines: VecDeque::new(), bytes: 0 }
    }

    pub fn push(&mut self, line: &str) -> ConsoleLine {
        let line = truncate(line);
        let item = ConsoleLine { seq: self.next_seq, line };
        self.next_seq += 1;
        self.bytes += item.line.len();
        self.lines.push_back(item.clone());
        while self.lines.len() > MAX_LINES || self.bytes > MAX_BYTES {
            match self.lines.pop_front() {
                Some(old) => self.bytes -= old.line.len(),
                None => break,
            }
        }
        item
    }

    /// Esvazia as linhas (novo servidor). Os números NÃO recomeçam: quem guardou um número antigo nunca o confunde com
    /// uma linha nova.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.bytes = 0;
    }

    pub fn since(&self, after: u64) -> ConsoleChunk {
        let last_seq = self.next_seq - 1;
        if after > last_seq {
            return ConsoleChunk { lines: Vec::new(), last_seq, gap: false, reset: true };
        }
        let gap = self.lines.front().is_some_and(|first| first.seq > after + 1);
        let lines = self.lines.iter().filter(|l| l.seq > after).cloned().collect();
        ConsoleChunk { lines, last_seq, gap, reset: false }
    }
}

fn truncate(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_string(),
    }
}

static BUFFER: Mutex<Buffer> = Mutex::new(Buffer::new());

/// Guarda a linha e a manda para a interface (evento `minecraft-log`, já com o número). O lock é segurado só para
/// guardar, nunca durante o envio nem I/O.
pub fn emit(app: &AppHandle, line: &str) {
    let item = BUFFER.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    let _ = app.emit("minecraft-log", &item);
}

/// Novo servidor: começa um console limpo.
pub fn clear() {
    BUFFER.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// A interface pede o que perdeu: tudo depois de `after_seq` (0 = tudo o que há).
#[tauri::command]
pub fn get_console_since(after_seq: u64) -> ConsoleChunk {
    BUFFER.lock().unwrap_or_else(|e| e.into_inner()).since(after_seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numera_em_ordem_e_devolve_so_o_que_falta() {
        let mut b = Buffer::new();
        for i in 1..=5 {
            b.push(&format!("linha {i}"));
        }
        let chunk = b.since(2);
        assert_eq!(chunk.last_seq, 5);
        assert!(!chunk.gap && !chunk.reset);
        assert_eq!(chunk.lines.iter().map(|l| l.seq).collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(chunk.lines[0].line, "linha 3");
        assert!(b.since(5).lines.is_empty(), "quem já viu tudo não recebe nada");
    }

    #[test]
    fn tudo_quando_pede_do_zero() {
        let mut b = Buffer::new();
        b.push("a");
        b.push("b");
        assert_eq!(b.since(0).lines.len(), 2);
    }

    #[test]
    fn avisa_quando_linhas_ficaram_para_tras() {
        let mut b = Buffer::new();
        for i in 0..(MAX_LINES + 20) {
            b.push(&format!("l{i}"));
        }
        let chunk = b.since(3);
        assert!(chunk.gap, "as primeiras linhas já saíram do buffer");
        assert_eq!(chunk.lines.len(), MAX_LINES);
        assert_eq!(chunk.lines.last().map(|l| l.seq), Some((MAX_LINES + 20) as u64));
        // quem viu até uma linha que ainda está no buffer não perdeu nada
        let seen = (MAX_LINES + 20 - 10) as u64;
        assert!(!b.since(seen).gap);
    }

    #[test]
    fn numero_de_outro_processo_pede_reinicio() {
        let mut b = Buffer::new();
        b.push("a");
        let chunk = b.since(9_999);
        assert!(chunk.reset && chunk.lines.is_empty());
        assert_eq!(chunk.last_seq, 1);
    }

    #[test]
    fn limpar_nao_reaproveita_numeros() {
        let mut b = Buffer::new();
        b.push("velho");
        b.clear();
        let novo = b.push("novo");
        assert_eq!(novo.seq, 2);
        let chunk = b.since(1);
        assert_eq!(chunk.lines, vec![novo]);
        assert!(!chunk.gap);
    }

    #[test]
    fn corta_linha_gigante_e_limita_a_memoria() {
        let mut b = Buffer::new();
        let huge = "é".repeat(MAX_LINE_CHARS + 500);
        let item = b.push(&huge);
        assert_eq!(item.line.chars().count(), MAX_LINE_CHARS + 1, "limite de caracteres + reticências, sem cortar no meio de um caractere");
        for _ in 0..2000 {
            b.push(&huge);
        }
        assert!(b.bytes <= MAX_BYTES + huge.len() * 2, "o buffer respeita o teto de memória");
        assert!(b.lines.len() <= MAX_LINES);
    }
}
