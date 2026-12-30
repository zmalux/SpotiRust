<p align="center"><img src="assets/icons/logo.svg" width="72" alt=""></p>
<h1 align="center">SpotiRust</h1>
<p align="center">O Spotify num app nativo em Rust, com plugins do Spicetify e músicas do YouTube e do SoundCloud.<br>
Sem Electron e sem navegador embutido.</p>

![Tela inicial do SpotiRust, com álbuns e músicas de demonstração](docs/home.png)

As músicas, playlists e curtidas vêm dos servidores do Spotify, com a sua conta. Só o app foi refeito.
As imagens desta página usam o catálogo fictício do modo de demonstração.

## Baixar e usar

1. Baixe o `spotirust.exe` na página de [Releases](https://github.com/zmalux/SpotiRust/releases). Não precisa instalar.
2. Abra e clique em **Entrar com o Spotify**. O navegador abre, você autoriza e volta para o app.

É preciso ter **Spotify Premium**. Contas criadas a partir de cerca de novembro de 2025 podem entrar e não conseguir tocar, porque o Spotify recusa a chave de áudio para clientes não oficiais ([librespot #1649](https://github.com/librespot-org/librespot/issues/1649)).

Para conhecer sem conta, rode `spotirust.exe --demo`.

## Memória

Medido em 30/12/2026 num PC com Windows, 10 segundos depois de abrir:

| | RAM privada | Conjunto de trabalho | CPU parada |
| --- | --- | --- | --- |
| Tela de login | 6,9 MB | 24,6 MB | 0% |
| Modo de demonstração, com capas e listas | 8,6 MB | 27,4 MB | 0% |

A RAM privada é o que só o app ocupa. O conjunto de trabalho soma partes que o Windows compartilha com outros programas. O consumo com a conta conectada e música tocando ainda não foi medido, e deve ser maior.

O que mantém o consumo baixo:

- A interface é desenhada pela CPU, com o renderizador por software do Slint. Não há Chromium.
- As listas só criam as linhas visíveis, e só elas baixam capas.
- As capas são reduzidas ao tamanho da tela, com limite fixo de quantas ficam na memória.
- As faixas são compartilhadas entre a página e a fila, sem cópias.

## O que ele faz

- Início, busca, playlists, álbuns, artistas, músicas curtidas, fila e rádio por música.
- Áudio de até 320 kbps, volume igualado entre faixas, aleatório e repetição.
- Controle de outros aparelhos com o Spotify aberto.
- Letra sincronizada e tela cheia.
- 79 paletas dos temas do Spicetify. Para usar outra, ponha o `color.ini` em `%APPDATA%\SpotiRust\themes`.

![Tela cheia com capa e letra](docs/cheia.png)

### YouTube e SoundCloud

Escolha a fonte na busca ou cole um link de música, álbum ou playlist do YouTube, YouTube Music ou SoundCloud. Não há outro login. As faixas entram na mesma fila das do Spotify, e as curtidas ficam salvas no computador.

Na primeira busca o app baixa o [yt-dlp](https://github.com/yt-dlp/yt-dlp) e o [QuickJS](https://github.com/quickjs-ng/quickjs) dos repositórios oficiais, confere a soma SHA-256 e depois mantém o yt-dlp atualizado. O áudio fica na memória só enquanto é usado. Enquanto busca ou abre uma faixa dessas, o yt-dlp roda como processo separado e gasta memória por alguns segundos.

## Plugins do Spicetify

Os originais são JavaScript que mexe na página do cliente oficial, então não rodam aqui. Estes foram reescritos em Rust:

| Spicetify | No SpotiRust |
| --- | --- |
| Trashbin | Pula sempre as músicas e artistas da lixeira |
| Loopy Loop | Repete o trecho entre os pontos A e B |
| Bookmark | Salva a música com a posição exata |
| Keyboard Shortcut | Atalhos no estilo Vim, menos as dicas de link (`f`) |
| Lyrics Plus | Letra do Spotify e, se faltar, do [LRCLIB](https://lrclib.net) |
| Pop-up Lyrics | Janela pequena com a letra, por cima das outras |
| New Releases | Lançamentos dos artistas seguidos |
| Auto Skip Explicit | Pula músicas explícitas |
| WebNowPlaying | Envia a música atual ao Rainmeter e aceita comandos |
| Shuffle+ e Full App Display | Já fazem parte do app |

Ficaram de fora: extensões `.js` do Marketplace, `user.css` e `theme.js` dos temas (só as cores são lidas), Auto Skip Video, o app do Reddit e bloqueio de anúncios.

![Lista de plugins, cada um com uma chave para ligar ou desligar](docs/plugins.png)

## Atalhos

| Tecla | Ação |
| --- | --- |
| Espaço | Tocar ou pausar |
| ← e → | Voltar ou avançar 5 s |
| Ctrl+← e Ctrl+→ | Trocar de música |
| Ctrl+↑ e Ctrl+↓ | Volume |
| Ctrl+K ou `/` | Buscar |
| `M` | Curtir |
| `B` | Salvar o ponto |
| `A`, `S`, `D` | Marcar início e fim do trecho, limpar |
| F11 | Tela cheia |

## Compilar

Requer Rust 1.92 ou mais novo.

```sh
git clone https://github.com/zmalux/SpotiRust
cd SpotiRust
cargo run --release            # ou: cargo run --release -- --demo
cargo test
cargo test -- --ignored        # também baixa o yt-dlp e testa os serviços de verdade
```

No Linux, instale antes `libasound2-dev` e `libfontconfig-dev`.

| Arquivo | Papel |
| --- | --- |
| `src/app.rs` | Controlador: fila, páginas e comandos. Não conhece a interface |
| `src/ui.rs`, `ui/*.slint` | Interface |
| `src/engine.rs` | Login, sessão e áudio do Spotify, pela librespot |
| `src/api.rs` | Catálogo e biblioteca |
| `src/ext.rs`, `src/tools.rs` | YouTube e SoundCloud |
| `src/plugins.rs`, `src/theme.rs`, `src/lyrics.rs`, `src/wnp.rs` | Plugins, temas, letras e WebNowPlaying |

## Seus dados

A senha é digitada na página do Spotify e nunca passa pelo app. A credencial da sessão fica em `%APPDATA%\SpotiRust\player` e é apagada em **Sair da conta**. Com o Lyrics Plus ligado, título, artista, álbum e duração vão ao lrclib.net quando o Spotify não tem a letra. O app não coleta nada.

## Antes de usar

Este é um projeto independente, sem vínculo com Spotify, YouTube ou SoundCloud.

- O Spotify não autoriza clientes de terceiros como este. O serviço pode mudar e parar de funcionar, e o uso é por conta de quem usa.
- Os termos do YouTube proíbem acessar o conteúdo por fora do site e do app, e os do SoundCloud têm restrições parecidas. Essa parte é opcional: sem usar a busca deles, nada é baixado nem contatado.
- Não há download de músicas nem bloqueio de anúncios.

## Créditos e licença

Construído com [librespot](https://github.com/librespot-org/librespot), [Slint](https://slint.dev), [rustify](https://github.com/Davidonchik/rustify), [Spicetify](https://github.com/spicetify/cli), [spicetify-themes](https://github.com/spicetify/spicetify-themes), yt-dlp, QuickJS-ng e LRCLIB. Detalhes em [NOTICE](NOTICE).

[GPL-3.0-or-later](LICENSE).
