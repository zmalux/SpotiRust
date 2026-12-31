# Segurança

## Avisar sobre uma falha

Use [Report a vulnerability](https://github.com/zmalux/SpotiRust/security/advisories/new). O aviso fica privado até a correção. Não envie senhas nem o arquivo `credentials.dat`.

## O que o app faz para se proteger

**Execução de comandos**
- O app não abre portas de rede para outros computadores e não tem nenhuma função que receba comandos do sistema. Durante o login, ele escuta só em `127.0.0.1`, até o navegador voltar.
- Links são abertos direto pelo Windows, sem `cmd` nem PowerShell, e só dos endereços do Spotify, YouTube e SoundCloud.
- O texto da busca chega ao yt-dlp depois de `--`, então nunca vira uma opção.
- No Windows, o processo não pode criar memória executável (Arbitrary Code Guard), o que barra shellcode comum. A versão da página de Releases também usa Control Flow Guard e pilha protegida pelo processador (CET).
- DLLs do sistema são procuradas só no System32, então uma DLL plantada na pasta do app não é carregada no lugar delas.

**Downloads**
- Só HTTPS, inclusive nos redirecionamentos. O áudio só vem dos servidores do YouTube e do SoundCloud.
- O yt-dlp só roda se a lista de somas tiver a assinatura OpenPGP do projeto dele e o arquivo bater com a soma. O QuickJS tem versão e soma fixas no código.
- O Soloist, player opcional do Spotify, vem do endereço oficial e, no Windows, só roda com assinatura digital válida da Spotify AB. A chave dele entra pela entrada padrão, nunca pela linha de comando.
- Imagens têm limite de tamanho ao serem abertas.

**Conta**
- A senha é digitada na página do Spotify. A credencial da sessão é cifrada com a conta do Windows (DPAPI): copiada para outro computador, não funciona. No Linux o arquivo só pode ser lido pelo dono.

**Cadeia de publicação**
- O executável é compilado pelo GitHub Actions, com ações fixadas por commit e dependências pelo `Cargo.lock`.
- Cada release traz `SHA256SUMS` e um atestado de origem. Para conferir:

  ```sh
  gh attestation verify SpotiRust-instalador.exe --repo zmalux/SpotiRust
  ```

## Limites

- O código é aberto (GPL-3.0), então engenharia reversa não revela nada que já não esteja aqui. Não há chave nem segredo dentro do executável (o ID do Discord é público e não dá acesso a nada), e a segurança não depende de esconder o funcionamento.
- Um programa malicioso que já rode com o seu usuário do Windows pode ler o que você pode ler, inclusive a credencial.
- O executável não tem assinatura digital de editora, que é paga. O SmartScreen pode avisar na primeira abertura.
- Avisos conhecidos em dependências da librespot e por que não afetam o app: [.cargo/audit.toml](.cargo/audit.toml).
