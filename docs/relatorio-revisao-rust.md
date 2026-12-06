# Relatório de revisão da migração para Rust

Em 6 de dezembro de 2026, as duas rodadas de revisão do Victoria MangoWM resultaram em **11 correções**. A revisão abrangeu as etapas 3A a 3F, incluindo as contribuições do Claude e a integração da shell Rust com os scripts de sessão e o instalador.

As correções passaram nos testes em uma sessão isolada. Na data do relatório, estão na árvore de trabalho do branch `etapa-3f-correcoes-ux-e-bugs`, sobre o commit `b41e87d`, ainda sem commit próprio. A instalação na sessão de uso diário está pendente.

## Configurações e instalação

| Problema | Correção |
| --- | --- |
| 1. A primeira migração podia remover regras de `custom.conf` mesmo quando a aplicação falhava. | A migração guarda o conteúdo original. Ao reverter, restaura as regras e verifica se houve edição concorrente antes de escrever no arquivo. |
| 2. Uma reversão podia desativar uma geração publicada por outro processo. | Antes de reverter, o Victoria adquire a trava e confere se `local/current` ainda aponta para a geração que falhou. |
| 3. Se o Mango recusasse a nova configuração, preferências rápidas alteradas na mesma operação podiam continuar ativas. | O Victoria aguarda o Mango aceitar a geração antes de pedir ao daemon que grave `settings.json` e `quick.json`. Isso mantém, por exemplo, o valor anterior de Não perturbe quando uma alteração de espaçamento falha. |
| 4. O instalador podia ativar uma versão antes de terminar de publicar seus executáveis. | A instalação prepara os links de comandos, preserva binários manuais e troca o link `current` por último. Se a publicação falhar, desfaz as mudanças nos links. |

Implementação em [aplicação de configurações](../victoria-shell/crates/victoria-settings/src/apply.rs) e [publicação de versões](../installer/deploy.py).

## Barra, notificações e Central de Controle

| Problema | Correção |
| --- | --- |
| 5. Alternar uma tag podia mudar a área de trabalho do monitor errado. | A barra e o IPC aguardam o sucesso de `focusmon` antes de executar `toggleview`. |
| 6. Uma imagem de notificação com metadados inválidos podia causar pânico no daemon. | O leitor valida o tamanho de cada linha e usa aritmética verificada para calcular quantos bytes a imagem exige. |
| 7. Conectar ao Wi-Fi bloqueava a interface enquanto o `nmcli` aguardava a rede. | A conexão roda em segundo plano. O painel continua recebendo entrada e impede uma segunda tentativa enquanto a primeira está em andamento. |
| 8. Uma falha temporária do NetworkManager podia deixar a barra sem o nome da rede até a próxima troca de interface ou IP. | O coletor repete consultas malsucedidas com intervalo crescente e cancela a repetição quando recebe o nome ou deixa de monitorar a rede. |
| 9. O seletor de energia podia aparecer indisponível mesmo com `powerprofilesctl` funcional. | Se a leitura por D-Bus falhar ou retornar uma lista vazia, o painel consulta o perfil ativo e os perfis disponíveis pela linha de comando. |

Implementação em [comandos de tag](../victoria-shell/crates/victoria-daemon/src/mango.rs), [notificações](../victoria-shell/crates/victoria-daemon/src/notify.rs), [coletor de rede](../victoria-shell/crates/victoria-daemon/src/collectors.rs) e [Central de Controle](../victoria-shell/crates/victoria-panels/src/control.rs).

## Atalhos e troca de barra

| Problema | Correção |
| --- | --- |
| 10. Atualizações que preservavam um `bind.conf` existente podiam deixar de configurar as teclas físicas de brilho. | A migração acrescenta cada atalho de brilho se a tecla estiver livre. Uma segunda instalação preserva os atalhos pessoais e evita duplicatas. |
| 11. Quando uma barra encerrava durante a inicialização, o diagnóstico podia indicar timeout e registrar código zero. | O script captura o código de saída no ramo de falha, antes do rollback. O registro distingue encerramento prematuro de tempo de espera esgotado. |

Implementação em [migração de atalhos](../scripts/install-controls.py) e [troca de barra](../scripts/bar-switch.sh).

## Validação

| Verificação | Resultado |
| --- | --- |
| Testes unitários do workspace Rust | 153 passaram |
| Testes Python do projeto | 130 passaram |
| Aceitação do daemon e da CLI | 67 passaram |
| Aceitação gráfica | 14 aberturas de painéis com liberação dos recursos ao fechar. As nove páginas de configurações foram exercitadas em dois monitores virtuais, incluindo alteração da barra, aplicação de uma geração e escolha de papel de parede. |
| Análise estática e formatação | Clippy passou com avisos tratados como erros. A formatação Rust e a verificação de espaços do diff também passaram. |

O teste de regressão do instalador força uma falha no último destino e verifica, em um diretório temporário, que a versão anterior continua ativa e o binário manual é preservado. O teste de migração de atalhos executa a instalação duas vezes. A suíte gráfica usou Mango headless, D-Bus privado e teclado virtual. O comportamento em hardware físico ficou fora dessa execução.

Referências de teste em [instalador](../tests/test_installer.py), [migração durante a instalação](../tests/test_deploy.py) e [suíte de aceitação](../victoria-shell/tests/acceptance.sh).
