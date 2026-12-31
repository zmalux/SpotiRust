<p align="center"><img src="assets/icons/logo.svg" width="72" alt=""></p>
<h1 align="center">SpotiRust</h1>
<p align="center">O Spotify num app nativo em Rust, com plugins do Spicetify e músicas do YouTube e do SoundCloud.<br>
Sem Electron e sem navegador embutido.</p>

![Tela inicial do SpotiRust, com álbuns e músicas de demonstração](docs/home.png)

As músicas, playlists e curtidas vêm dos servidores do Spotify, com a sua conta. Só o app foi refeito.
As imagens desta página usam o catálogo fictício do modo de demonstração.

## Baixar e usar

1. Baixe o `SpotiRust-instalador.exe` na página de [Releases](https://github.com/zmalux/SpotiRust/releases) e abra. Ele instala só para você, sem pedir administrador. O executável não tem assinatura paga, então o Windows pode avisar na primeira vez.
2. Abra o SpotiRust e clique em **Entrar com o Spotify**. O navegador abre, você autoriza e volta para o app.

É preciso ter **Spotify Premium**. Em algumas contas o Spotify recusa a chave de áudio para clientes não oficiais ([librespot #1649](https://github.com/librespot-org/librespot/issues/1649)). Quando isso acontece, o app procura a mesma música no YouTube pelo título, artista e duração e toca de lá, com a sua biblioteca igual. Pode vir outra versão da música, e dá para desligar em Configurações.

Prefere não instalar? O `spotirust.exe`, na mesma página, é o app inteiro num arquivo só.

Para o app abrir junto com o Windows, minimizado, marque a opção no instalador ou em Configurações. Desinstalar tira o app e essa opção; suas preferências ficam em `%APPDATA%\SpotiRust` até você apagar a pasta.

Para conhecer sem conta, rode `spotirust.exe --demo`.

## Memória

Medido em 30/12/2026 num PC com Windows, na versão 0.3:

| | RAM privada | Conjunto de trabalho | CPU parada |
| --- | --- | --- | --- |
| Modo de demonstração, com capas e listas | 11,8 MB | 28,9 MB | 0% |

A RAM privada é o que só o app ocupa. O conjunto de trabalho soma partes que o Windows compartilha com outros programas. Na versão 0.2, com a conta conectada e depois de alguns minutos de uso, foram 36,4 MB privados e 63,9 MB de conjunto de trabalho. Um clipe aberto em 720p soma uns 35 MB, medido no Linux.

O que mantém o consumo baixo:

- A interface é desenhada pela CPU, com o renderizador por software do Slint. Não há Chromium.
- As listas só criam as linhas visíveis, e só elas baixam capas.
- As capas são reduzidas ao tamanho da tela, com limite fixo de quantas ficam na memória.
- As faixas são compartilhadas entre a página e a fila, sem cópias.

## O que ele faz

- Início, busca, playlists, álbuns, artistas, músicas curtidas e fila.
- Rádio: o botão de ondas monta uma sequência de músicas parecidas com a atual. Sem ela, quando a fila acaba o app continua com parecidas, e dá para desligar isso em Configurações.
- Videoclipe no painel da música, na página ou em tela cheia, com a imagem no ritmo do som.
- Músicas do Spotify pelo [player oficial](#player-oficial-do-spotify), para contas em que o áudio direto é recusado.
- Atividade no Discord com capa, música, artista e barra de tempo, venha a música de onde vier.
- Áudio de até 320 kbps, volume igualado entre faixas, aleatório e repetição.
- Controle de outros aparelhos com o Spotify aberto.
- Letra sincronizada e tela cheia.
- 79 paletas de temas do Spicetify incluídas, e um botão que traz as cores de todos os temas do Marketplace (922 esquemas em 30/12/2026). Para usar outra, ponha o `color.ini` em `%APPDATA%\SpotiRust\themes`.

![Tela cheia com capa e letra](docs/cheia.png)

### YouTube e SoundCloud

Escolha a fonte na busca ou cole um link de música, álbum ou playlist do YouTube, YouTube Music ou SoundCloud. Não há outro login. As faixas entram na mesma fila das do Spotify, e as curtidas ficam salvas no computador.

A busca e o áudio são pedidos direto aos dois serviços, e a música começa a tocar enquanto ainda baixa.

Para abrir links de playlists, ou se o caminho direto falhar, o app baixa o [yt-dlp](https://github.com/yt-dlp/yt-dlp) e o [QuickJS](https://github.com/quickjs-ng/quickjs) dos repositórios oficiais, confere a assinatura e a soma SHA-256 e depois mantém o yt-dlp atualizado. O áudio fica na memória só enquanto é usado. Nesses casos o yt-dlp roda como processo separado e gasta memória por alguns segundos.

### Videoclipes

Quando a música tem clipe oficial, ele aparece sem som no painel ao lado, no lugar da capa. Dá para desligar em Configurações. O botão de vídeo no player abre o clipe da música atual em tamanho grande. Nas do YouTube é o próprio vídeo. Nas do Spotify e do SoundCloud o app procura o clipe pelo título, artista e duração, e o som passa a ser o do clipe até a música acabar.

O vídeo vem do YouTube em H.264, em até 720p na página e 360p no painel, e é decodificado pelo processador. Só dois trechos de poucos segundos ficam na memória, e tudo é liberado quando o vídeo sai da tela.

### Player oficial do Spotify

O Spotify não entrega a chave de áudio a players de terceiros em muitas contas, principalmente nas mais novas. Para elas o app usa o [Soloist](https://developer.spotify.com/documentation/soloist), o player sem janela que o próprio Spotify publica para uso pessoal. Precisa de conta Premium.

1. Em Configurações, clique em "Criar minha chave" e gere a chave no site do Spotify.
2. Cole a chave no campo e clique em "Ligar". O app baixa o Soloist do endereço oficial do Spotify e, no Windows, só o abre se a assinatura digital for da Spotify AB.
3. Uma única vez, abra o app oficial do Spotify na mesma rede, toque algo e escolha o aparelho "SpotiRust".

A chave é de cada pessoa. Ela vai direto para o Soloist, que a guarda, e não passa pela linha de comando nem por registros. O Soloist roda como processo separado, com memória própria, e fecha junto com o app. Sem ele, as músicas recusadas continuam vindo do YouTube.

### Discord

Com o Discord aberto no computador, a música aparece no perfil sem configurar nada, enquanto toca. Para não mostrar, desligue em Configurações.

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
| Sleep Timer | Para a música em 15, 30 ou 60 minutos, ou no fim da faixa |
| Dynamic Theme | A cor de destaque acompanha a capa |
| Sort Play | Ordena a lista por título, álbum ou duração e toca nessa ordem |
| Playlist Stats | Número de músicas e duração da lista |
| Volume Percentage | Volume em porcentagem e ajuste pela roda do mouse |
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
| `src/soloist.rs` | Player oficial do Spotify, como processo filho |
| `src/discord.rs` | Atividade no Discord, pelo canal local |
| `src/api.rs` | Catálogo e biblioteca |
| `src/web.rs`, `src/stream.rs` | Consultas ao YouTube e ao SoundCloud e áudio que toca enquanto baixa |
| `src/ext.rs`, `src/tools.rs` | Player dessas fontes e a reserva com o yt-dlp |
| `src/decode.rs` | Decodificador do áudio externo, com pulos exatos |
| `src/clip.rs`, `src/fmp4.rs` | Videoclipe: leitura por trechos, decodificação e sincronia |
| `src/guard.rs`, `src/win.rs` | Proteções do processo, credencial cifrada, ícone e início com o Windows |
| `instalador/spotirust.iss` | Instalador, feito com o Inno Setup |
| `src/plugins.rs`, `src/theme.rs`, `src/market.rs`, `src/lyrics.rs`, `src/wnp.rs` | Plugins, temas, letras e WebNowPlaying |

## Seus dados

A senha é digitada na página do Spotify e nunca passa pelo app. A credencial da sessão fica em `%APPDATA%\SpotiRust\player`, cifrada com a sua conta do Windows, e é apagada em **Sair da conta**. As proteções do app e os limites delas estão em [SECURITY.md](SECURITY.md). Com o Lyrics Plus ligado, título, artista, álbum e duração vão ao lrclib.net quando o Spotify não tem a letra. O app não coleta nada.

## Antes de usar

Este é um projeto independente, sem vínculo com Spotify, YouTube ou SoundCloud.

- O Spotify não autoriza clientes de terceiros como este. O serviço pode mudar e parar de funcionar, e o uso é por conta de quem usa.
- Os termos do YouTube proíbem acessar o conteúdo por fora do site e do app, e os do SoundCloud têm restrições parecidas. Essa parte é opcional: sem usar a busca deles e com a troca automática e o clipe do painel desligados em Configurações, nada é baixado nem contatado.
- Não há download de músicas nem bloqueio de anúncios.

## Créditos e licença

Construído com [librespot](https://github.com/librespot-org/librespot), [Slint](https://slint.dev), [OpenH264](https://github.com/cisco/openh264), [rustify](https://github.com/Davidonchik/rustify), [Spicetify](https://github.com/spicetify/cli), [spicetify-themes](https://github.com/spicetify/spicetify-themes), yt-dlp, QuickJS-ng e LRCLIB. Detalhes em [NOTICE](NOTICE).

[GPL-3.0-or-later](LICENSE).
