# Etapa 3C · Painéis efêmeros do Victoria

Trabalho realizado na branch `etapa-3c-panels-rust`, a partir de `db53ecb` da Etapa 3B. As sessões de teste usaram HOME e diretórios XDG temporários. A instalação e o backend da sessão pessoal foram preservados.

## Entrega

| Componente | Comportamento implementado |
| --- | --- |
| Ciclo de vida | O daemon abre um processo por tipo e seat. Pedidos repetidos retornam o PID da instância. Cada processo cria uma superfície Layer Shell no monitor de destino, recebe o snapshot inicial por IPC e libera suas reservas de serviço ao fechar. |
| Central de controle | Avatar e data, Settings, bloqueio, notificações, volume e microfone, DND, luz noturna, inibição de ociosidade, desempenho, foco e perfil de energia quando disponível. A expansão dos controles dispara a busca Wi-Fi ou Bluetooth. A conexão que inicia a descoberta Bluetooth também a encerra. |
| Mixer | Exibe dispositivos e fluxos de reprodução ou captura. A troca de dispositivo usa a API Pulse nativa, aguarda a confirmação do novo padrão e reúne as falhas individuais de migração. Fontes de monitor ficam fora da seleção de microfones. |
| Calendário | Navegação mensal e retorno ao dia atual. A semana começa na segunda em `dmy` e no domingo em `mdy`. O painel pede clima enquanto aberto e somente com o serviço habilitado e uma cidade preenchida. |
| Bandeja e mídia | Menus D-Bus com submenus, seleção, separadores e ícones. O painel MPRIS exibe capa, posição e controles de transporte, repetição, shuffle e seleção de player. O seek é enviado ao soltar o botão. |
| Launcher | Índice binário de arquivos Desktop Entry, precedência XDG, busca insensível a acentos, ranking por frequência e calculadora aritmética com limites. O GIO aplica as regras de argumentos e field codes ao abrir um aplicativo. |
| Clipboard | A lista preserva a linha original em bytes. O conteúdo decodificado segue por um pipe até o `wl-copy`. Miniaturas usam decodificação separada e cache privado. Inclui exclusão individual e confirmação para limpar o histórico. |
| Captura e sessão | A central aciona captura de região, janela ou tela, anotação e gravação. O daemon supervisiona o `wf-recorder`, que continua após o fechamento da central. Reinício e desligamento exigem confirmação na interface. |

Os painéis usam `victoria-ui`, SCTK, tiny-skia e cosmic-text. A primeira apresentação precede a descoberta de dispositivos, a leitura de miniaturas e o carregamento das capas. A renderização reaproveita regiões que permaneceram iguais. A consulta de glifos na fonte carregada evita invocar o Fontconfig repetidamente para texto ASCII.

## Integração e reprodução

A suíte cria dois outputs Mango de 1440 × 1000 a 180 Hz, com fatores 160/120 e 120/120. Ela usa PipeWire, WirePlumber e PulseAudio em diretórios temporários, dois dispositivos de saída, duas fontes e fluxos reais de reprodução e captura. Os serviços D-Bus de teste fornecem um player, capa, menu de bandeja e adaptadores reproduzíveis. O modo opcional `--hardware` conecta somente o painel de controle ao barramento de sistema para verificar descoberta nos adaptadores físicos.

Rode os comandos no diretório `victoria-shell`. A integração gráfica requer o Mango com backend headless, `wlr-randr`, `grim`, `wtype`, `cliphist`, `wl-clipboard`, `gio`, `notify-send`, PipeWire com a interface Pulse, `pactl`, `pacat`, `wf-recorder`, `ffprobe`, Python com Pillow, dbus-python e PyGObject. A variável `WTYPE` permite indicar o executável instalado (por exemplo, `WTYPE="$PWD/target/panel-test-tools/usr/bin/wtype"` quando o pacote não está no sistema).

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
VICTORIA_BIN="$PWD/target/release" VICTORIA_TEST_SCREENSHOTS="$PWD/target/panel-screens" tests/acceptance.sh
VICTORIA_BIN="$PWD/target/release" VICTORIA_TEST_TIMINGS="$PWD/target/panel-timings.json" tests/perf.sh
python3 tests/panels.py --hardware --bin "$PWD/target/release"
```

Para manter o avaliador aritmético `meval` 0.2 compatível com a ferramenta Rust usada aqui, o lockfile fixa o porte para `nom` 8 na revisão `19ba784` de um fork. A proposta upstream foi encerrada sem incorporação. [Proposta de atualização do meval](https://github.com/rekka/meval-rs/pull/35)

## Resultados medidos

Medições de 6 de dezembro de 2026, binários release, sessão Mango headless com dois outputs (escala 160/120 e 120/120).

| Verificação | Resultado |
| --- | --- |
| `cargo fmt`, `clippy -D warnings`, `cargo test`, build release | Sem erros nem avisos. 107 testes Rust, 6 deles em `victoria-panels`. |
| Suíte Python do repositório | 117 testes aprovados. |
| `tests/acceptance.sh` | 52 verificações aprovadas, mais o roteiro interativo dos painéis. |
| `tests/perf.sh`, 50 aberturas | Primeiro commit p50 3,72 ms e p95 6,50 ms. Primeira apresentação p50 6,18 ms, p95 9,90 ms e máximo 11,28 ms. Cada processo saiu e liberou suas reservas. |
| Daemon ocioso | 10,8 MiB de RSS, 2 threads, 23 FDs e 0,0 % de CPU. |

## Gate visual

As capturas em `capturas/` vêm de `grim` em cada output, com `control`, `mixer`, `calendar`, `launcher`, `clipboard`, `tray` e `media`. `control-*-end.png` mostra a última página da central, com o histórico de notificações. A inspeção encontrou um defeito: o `cliphist` não resume WebP, e a lista mostrava os bytes brutos da imagem com glifos de substituição. O parser agora classifica prévias com assinatura de imagem, UTF-8 inválido ou caracteres de controle como binárias. Essas entradas recebem um rótulo neutro e miniatura, e a linha original continua intacta para o `cliphist decode`.
