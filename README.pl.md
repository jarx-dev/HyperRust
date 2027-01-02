<p align="center">
  <a href="README.md">English</a> | <b>Polski</b>
</p>

<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" width="112" alt="Ikona HyperRust">
</p>

<h1 align="center">HyperRust</h1>

<p align="center">
  <b>Dyktowanie promptów dla agentów AI na Windows, napisane w Rust.</b><br>
  Przytrzymujesz skrót, mówisz, puszczasz, a tekst ląduje w aktywnym oknie po ćwierć sekundy.
</p>

<p align="center">
  <b><a href="https://github.com/jarx-dev/HyperRust/releases/latest">Pobierz najnowszą wersję</a></b>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Tauri%202-orange?logo=rust" alt="Rust, Tauri 2">
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4?logo=windows" alt="Windows 10 i 11">
  <img src="https://img.shields.io/badge/licencja-MIT-green" alt="Licencja MIT">
</p>

<p align="center">
  <img src="docs/screenshots/overview.png" alt="Okno ustawień, strona Przegląd: skrót, tryb, dostawcy, saldo kont i ostatnie dyktowania">
  <br><sub>Wszystkie zrzuty pokazują dane demonstracyjne (zmyślone dyktowania i salda).</sub>
</p>

> **English in short:** a fast push-to-talk dictation app for Windows, written in Rust with
> Tauri 2. Hold a key, speak, release: the transcript, optionally tidied up by an LLM, is pasted
> into the active window. Audio streams to the speech-to-text service while you speak (ElevenLabs
> Scribe, xAI, OpenAI or OpenRouter), so only ~0.25 s is left after you let go. Modes decide what
> happens to the text, a dictionary fixes names the model gets wrong, and the app tracks your
> provider balances. Single portable EXE, keys in the Windows Credential Manager, English or Polish UI.

---

## Dlaczego

Dyktowanie poleceń dla Claude Code, Codexa czy ChatGPT jest szybsze niż pisanie, ale tylko wtedy,
gdy narzędzie nie każe czekać. W HyperRust zależy mi na tym, żeby od puszczenia klawisza do
wklejenia tekstu minęło jak najmniej czasu. W trybie strumieniowym obsługiwane modele
rozpoznają mowę już w trakcie dyktowania. Rozpoznawanie wsadowe i opcjonalna korekta tekstu
zaczynają się po puszczeniu klawisza.

Po premierze GPT-6.3 Astra zauważyłem, jak dobrze ten model rozumie, co dzieje się na filmie.
Dlatego dodałem [nagrywanie ekranu z komentarzem](#nagranie-ekranu-z-komentarzem-dla-t3).
Mogę pokazać agentowi projekt dokładnie w tym stanie, w którym nad nim pracuję, odtworzyć
błąd krok po kroku i powiedzieć, czego się spodziewałem, gdy na ekranie wciąż widać problem.

Tak działa dyktowanie:

```
hook klawiatury (WH_KEYBOARD_LL) → mikrofon (WASAPI, 16 kHz mono, 300 ms sprzed naciśnięcia)
  → STT na żywo (WebSocket) → [post-processing LLM, streaming SSE]
  → schowek + Ctrl+V → przywrócenie poprzedniego schowka
```

## Co potrafi

**Dyktowanie**
- Globalny skrót dyktowania, domyślnie `Ctrl+Shift+Space`: przytrzymaj (push-to-talk) albo stuknij dwa
  razy (nagrywanie bez trzymania). Może to być sam modyfikator, np. `RightCtrl`. Escape anuluje.
- Krótkie piknięcie na początku i końcu nagrania, wskaźnik nagrywania z poziomem dźwięku, który
  nie zabiera fokusu. Kliknięcie w niego kończy dyktowanie, a w nazwę trybu przełącza tryb.
- Odporność: gdy streaming zawiedzie, to samo nagranie idzie wsadowo; gdy zawiedzie LLM, wkleja
  się surowa transkrypcja. Drugie konto ElevenLabs przejmuje dyktowanie, gdy na pierwszym
  skończą się kredyty.
- Rezerwa offline: gdy dostawca zawiedzie albo nie ma internetu, nagranie rozpoznaje na procesorze
  lokalny model ([TinyASR](https://github.com/dkaraush/tinyasr) Telegrama, 75 języków). Gorzej radzi
  sobie z nazwami i terminami technicznymi, więc wchodzi tylko wtedy, gdy chmura nie może. Aplikacja
  pobiera go raz (ok. 35 MB), powiadamia o nowszym modelu i aktualizuje go jednym kliknięciem na
  stronie „Rozpoznawanie mowy”.

<p align="center"><img src="docs/screenshots/overlay.png" width="420" alt="Wskaźnik nagrywania z falą dźwięku i nazwą trybu"></p>

**Tryby i post-processing**
- „Bez AI” wkleja transkrypcję od razu, „Porządkowanie tekstu” poprawia interpunkcję
  i wypełniacze, a „Prompt dla agenta” redaguje minimalnie: usuwa „yyy” i samopoprawki, poprawia
  nazwy techniczne („git czekaut” → `git checkout`), a twoich słów i tonu nie rusza.
- Każdy tryb może mieć własny model i prompt. Wykonawca: OpenRouter, dowolny endpoint zgodny
  z OpenAI (np. CLIProxy na subskrypcji), `claude -p` albo `codex exec`.
- Słownik nazw, które rozpoznawanie przekręca (`Claude Code = Cloud Code`): podpowiada je
  ElevenLabs, trafia do promptu i poprawia wklejany tekst także bez AI.
- Ranking modeli post-processingu odświeżany codziennie: każdy nowy model czatu z OpenRouter
  dostaje te same polskie dyktowania, ślepy sędzia ocenia wynik, a tabela pokazuje ocenę, czas
  i koszt. Model z rankingu wybierasz jednym kliknięciem.

<p align="center"><img src="docs/screenshots/modes.png" alt="Strona Tryby: tryb aktywny, rodzaj trybu, model i prompt"></p>

**Przegląd i historia**
- Saldo ElevenLabs i OpenRouter z prognozą, na ile starczy, także w dymku ikony w zasobniku.
- Nowe modele STT i LLM z ostatnich 45 dni, zużycie z 7 i 30 dni, czasy etapów i koszt każdego
  dyktowania.
- Gdy firma, z której modelu rozpoznawania mowy korzystasz, doda nowszy, dowiesz się z powiadomienia
  Windows (raz) i z belki w oknie ustawień.
- Historia dyktowań z wyszukiwarką: surowa transkrypcja obok wklejonego tekstu.

<p align="center"><img src="docs/screenshots/history.png" alt="Strona Historia: dyktowania pogrupowane po dniach z transkrypcją i wynikiem"></p>

**Wygląd**
- Jasny i ciemny motyw według ustawień Windows, interfejs po angielsku albo po polsku (Ogólne → Language / Język; nowa instalacja startuje po angielsku, a ustawienia sprzed tej zmiany zostają po polsku).

<p align="center"><img src="docs/screenshots/dark.png" alt="Okno ustawień w ciemnym motywie"></p>

## Szybkość

Zmierzone od puszczenia klawisza, 12 s polskiej mowy:

| Konfiguracja | Czas |
|---|---|
| ElevenLabs na żywo, tryb „Bez AI” | 0,21–0,30 s |
| ElevenLabs na żywo + Gemini 3.1 Flash Lite przez OpenRouter | 0,96–1,18 s |
| ElevenLabs na żywo + Haiku 5.5 przez OpenRouter | 1,49–1,75 s |
| Rozpoznawanie i Haiku 5.5, oba przez OpenRouter (bez streamingu) | 2,23–2,49 s |

Wklejenie trwa kilka milisekund. Pełne pomiary, porównanie dostawców i modeli oraz uzasadnienie
domyślnych ustawień: [docs/szczegoly.md](docs/szczegoly.md).

## Pobierz

Gotowy plik EXE jest w [wydaniach](https://github.com/jarx-dev/HyperRust/releases/latest). Pobierz go
do zapisywalnego folderu, np. `%LOCALAPPDATA%\HyperRust\`, i uruchom, bez instalacji (Windows 10
lub 11, WebView2 jest w systemie). Kolejne wydania program pobiera sam, gdy nic nie dyktujesz.
Plik nie jest podpisany, więc za pierwszym razem Windows może ostrzec przed nieznanym wydawcą:
„Więcej informacji” → „Uruchom mimo to”.

Pierwsze uruchomienie do dyktowania (jeśli chcesz tylko nagrać film, przejdź do
[nagrywania ekranu](#nagranie-ekranu-z-komentarzem-dla-t3)):

1. Otworzą się ustawienia. Na stronie „Klucze API” wpisz klucz [ElevenLabs](https://elevenlabs.io)
   (rozpoznawanie mowy) i [OpenRouter](https://openrouter.ai) (post-processing). Jeśli używasz tylko
   OpenRouter, wybierz go w **Rozpoznawanie mowy → Dostawca** i zapisz ustawienia.
   Rozpoznawanie będzie wtedy wsadowe (około sekundy dłużej).
2. Przytrzymaj `Ctrl+Shift+Space` w dowolnym polu tekstowym, powiedz coś i puść.
3. Opcjonalnie włącz „Uruchamiaj z Windows” (menu ikony w zasobniku albo strona „Ogólne”).

## Nagranie ekranu z komentarzem dla T3

### Przygotuj komputer do nagrywania

- **Lokalny MP4** wymaga Windows 10/11, WebView2, wolnego miejsca na dysku i działającego mikrofonu.
  W ustawieniach Windows zezwól aplikacjom klasycznym na dostęp do mikrofonu. Jeśli chcesz użyć
  innego mikrofonu niż domyślny, wybierz go w HyperRust w sekcji **Dźwięk i mikrofon** i kliknij **Zapisz**.
  Film nagrasz bez internetu, klucza API, T3 i konkretnego modelu AI.
  Bez klucza do rozpoznawania mowy HyperRust otwiera ustawienia przy starcie. Możesz od razu przejść do **Skrótów**.
- **FFmpeg 7.1 lub nowszy** z obsługą `gdigrab`, `libx264` i `aac` jest potrzebny tylko do filmów.
  Przypisz skrót w **Skróty → Ekran i mikrofon**. HyperRust sprawdzi FFmpeg bez nagrywania.
  Jeśli go brakuje, kliknij **Zainstaluj FFmpeg**. WinGet pobierze i zainstaluje pakiet
  `Gyan.FFmpeg` na Twoim koncie Windows od razu po kliknięciu, niezależnie od zapisu skrótu.
  Poczekaj na wynik sprawdzenia i zapisz skrót.
  Jeśli WinGet jest niedostępny lub sprawdzenie się nie powiedzie, pobierz [wersję FFmpeg dla Windows](https://ffmpeg.org/download.html#build-windows),
  rozpakuj ją i w oknie **Zmienne środowiskowe** dodaj do zmiennej użytkownika `Path` pełną
  ścieżkę folderu z `ffmpeg.exe` (zwykle `bin`). Zastąp poprzednią wersję lub umieść nowy
  folder przed nią w PATH. Zakończ HyperRust z zasobnika i uruchom ponownie.
- **Opcjonalne napisy SRT** wymagają internetu i klucza API dostawcy wybranego w sekcji
  **Rozpoznawanie mowy**. Wpisz go w **Kluczach API**. W polu **Rozpoznawanie mowy → Język**
  domyślnie jest polski (`pl`), także w angielskim interfejsie. Dla angielskiego wpisz `en`,
  a dla automatycznego wykrywania wyczyść pole. Zapisz zmiany. Włącz napisy tylko wtedy,
  gdy zgadzasz się na wysłanie dźwięku.

Jeśli masz przypisany skrót nagrywania, otwarcie **Skrótów** ponownie sprawdza FFmpeg.
Komunikat o błędzie instalacji lub potrzebie restartu pozostaje do kliknięcia **Sprawdź ponownie** lub ponownego uruchomienia HyperRust.
Gdy przy próbie nagrania brakuje FFmpeg, HyperRust otwiera tę stronę. Niczego nie instaluje bez zgody.
Po ręcznej instalacji kliknij **Sprawdź ponownie**. Możesz też w nowym oknie PowerShell
sprawdzić ścieżkę, wersję i obecność `gdigrab`, `libx264` i `aac`:

```powershell
where.exe ffmpeg.exe
ffmpeg.exe -version
ffmpeg.exe -hide_banner -devices | Select-String 'gdigrab'
ffmpeg.exe -hide_banner -encoders | Select-String '\s(libx264|aac)\s'
```

### Nagraj film i przekaż go agentowi

1. Skrót nagrywania jest domyślnie wyłączony. Wybierz **Skróty → Ekran i mikrofon → Zmień**,
   naciśnij np. `Ctrl+Shift+F9` i zapisz. Na pierwszą próbę zostaw napisy wyłączone.
2. Ukryj prywatne okna i powiadomienia na **wszystkich monitorach**. Naciśnij wybrany skrót.
   Gdy zobaczysz „Ekran + mikrofon”, pokaż problem i opisz go do mikrofonu wybranego w HyperRust.
   Na próbę wystarczy kilka sekund komentarza. Dźwięk systemowy nie jest nagrywany. Na ten czas dyktowanie jest wstrzymane.
   Domyślnie na pulpicie i w filmie widać czerwoną smugę za kursorem (zanika po 0,7 s)
   oraz pulsujący okrąg przy kliknięciu. Przy dużych ruchach kursora smuga może być krótsza.
   W **Skróty → Czas zanikania smugi** wybierz od 0,2 do 2,0 s co 0,1 s i zapisz przed
   nagraniem. Czas pulsowania po kliknięciu pozostaje taki sam.
   Aby wyłączyć oba efekty, przed nagraniem wyłącz „Wyróżnij kursor”
   w „Skrótach” i zapisz ustawienia.
3. Ten sam skrót lub kliknięcie wskaźnika kończy nagranie. Po 5 minutach zapis następuje automatycznie.
   Esc w dowolnej aplikacji lub rozpoczęcie zmiany skrótu odrzuca nagranie. Skrót wyłączysz przez „Zmień” → Delete → „Zapisz”.
   Zamknięcie HyperRust z zasobnika kończy zapis. Po błędzie kodowania w folderze może pozostać częściowy film.
4. Eksplorator zaznaczy lokalny MP4 w `%LOCALAPPDATA%\HyperRust\Recordings`. Odtwórz go i sprawdź treść.
   Domyślnie komentarz pozostaje lokalny. Aby uzyskać transkrypcję, przed nagraniem włącz
   **Skróty → Zapisuj napisy SRT** i zapisz ustawienia. Po udanym zapisie MP4 HyperRust wyśle
   dźwięk mikrofonu do wybranego dostawcy rozpoznawania mowy (możliwe opłaty). Obraz zostaje na komputerze.
   ElevenLabs podaje czasy słów. Przy innych dostawcach HyperRust wysyła osobno krótkie fragmenty
   i ustala przybliżone czasy na podstawie pauz. Podczas tworzenia napisów można dyktować.
   Na czas transkrypcji (do 2 minut) MP4 pozostaje zablokowany. Potem można go otworzyć,
   przenieść lub nagrać kolejny film. Słownik dyktowania nie jest wysyłany. Błąd napisów nie usuwa MP4.
   Jeśli w chwili zakończenia transkrypcji dyktujesz, otwórz folder Recordings samodzielnie.
   Film i napisy nie trafiają automatycznie do historii ani T3.
5. Na komputerze z nagraniem otwórz w T3 wątek docelowego środowiska i przeciągnij **MP4 oraz opcjonalny
   plik SRT o tej samej nazwie** do wiadomości.
   Poczekaj na załadowanie załącznika i wyślij np. „Przeanalizuj obraz i komentarz, podaj znaczniki czasu”.
   Sama ścieżka Windows nie wystarczy agentowi na innym komputerze. Jeśli serwer odrzuca załącznik,
   przenieś plik ręcznie do prywatnego katalogu poza repozytorium na komputerze agenta i podaj tamtejszą ścieżkę.

## Prywatność

- Nagrania ekranu domyślnie pozostają na komputerze. Po włączeniu napisów SRT HyperRust wysyła
  dźwięk mikrofonu do dostawcy rozpoznawania mowy po zapisaniu MP4. Sam program nigdy nie wysyła filmu.

- Klucze są wyłącznie w Menedżerze poświadczeń Windows (usługa `HyperRust`), nigdy w pliku
  ustawień. Każdy klucz trafia tylko do swojego dostawcy.
- Nagranie dyktowania idzie do wybranego dostawcy rozpoznawania mowy, a transkrypcja do wybranego wykonawcy
  post-processingu. Historia dyktowań zostaje w `%LOCALAPPDATA%\HyperRust\logs\history.jsonl`;
  tylko gdy historia jest włączona i wypełnisz pole „Serwer historii”, najnowsze wpisy idą też na ten
  adres. Dziennik aplikacji nie zawiera dyktowanego tekstu. Po awarii aplikacja wysyła też raport
  opisany niżej.
- Po starcie, a potem raz na dobę aplikacja pobiera publiczną listę modeli OpenRouter, bez klucza
  i bez Twoich danych, żeby sprawdzić, czy jest nowszy model rozpoznawania mowy.
- Przy włączonej „Rezerwie offline” (domyślnie) pobiera też model offline z Hugging Face, a po starcie
  i potem raz na dobę pyta tam o nowszy. Nagranie nie jest do tego nigdzie wysyłane; transkrypcja nadal
  idzie do wykonawcy post-processingu, jeśli tryb używa AI.
- Ustawienia: `%APPDATA%\HyperRust\settings.json`. Historię wyłączysz na stronie „Ogólne”.

## Raporty o awariach

Gdy HyperRust się wywróci (panika w Rust), wysyła jeden anonimowy raport. Domyślnie jest to
włączone; wyłączysz przełącznikiem „Wysyłaj raporty o awariach” na stronie „Ogólne”. Zmiana działa
po zapisaniu ustawień.

Raport zawiera tylko wersję aplikacji (identyfikator kompilacji, który porównuje aktualizator),
wersję Windows i miejsce w kodzie źródłowym HyperRust, w którym się wywrócił (`plik:linia`). Idzie po
pierwszej panice w danym uruchomieniu, najwyżej raz na uruchomienie. To cały raport (trzy linie koperty Sentry):

```json
{"event_id":"5f0c9a2e7b1d4e3f8a6b0c1d2e3f4a5b"}
{"type":"event"}
{"event_id":"5f0c9a2e7b1d4e3f8a6b0c1d2e3f4a5b","level":"fatal","platform":"native","release":"hyperrust@3f74580-1763800000","environment":"production","contexts":{"os":{"name":"Windows","version":"10.0.26100"}},"exception":{"values":[{"type":"panic","value":"src/controller.rs:123","mechanism":{"type":"panic","handled":false}}]},"fingerprint":["src/controller.rs:123"]}
```

Żądanie ma też nagłówki `User-Agent` i `X-Sentry-Auth` z nazwą i wersją aplikacji oraz publicznym
kluczem projektu; nic więcej.

Nigdy nie zawiera:

- treści komunikatu paniki (może cytować dyktowany tekst, nazwę pliku albo klucz);
- nazw ani ścieżek Twoich plików, nazwy komputera, nazwy użytkownika, adresów e-mail, dyktowanego
  tekstu, ustawień, kluczy, logów ani zmiennych środowiska;
- identyfikatora instalacji ani użytkownika, breadcrumbs ani danych sesji.

Dla kodu bibliotek ścieżka zostaje skrócona do `<crate>/src/...` (np.
`tokio-1.48.0/src/runtime/park.rs`), dla biblioteki standardowej do `core/src/...`, a każda inna
ścieżka bezwzględna do samej nazwy pliku, więc nie trafia żaden katalog maszyny, która zbudowała EXE.

Raport trafia na serwer Rustrak (open source, zgodny z Sentry) pod `errors.jarx.pl`, utrzymywany
przez autora. Nie jest przekazywany firmom trzecim; ruch przechodzi przez Cloudflare, jak w każdej
stronie za Cloudflare. Raport nie zawiera adresu IP, ale serwer, jak każdy serwer WWW, widzi IP
połączenia w logu dostępu. Raporty wysyłają tylko kompilacje release na Windows, z limitem
3 sekund, a błędy są pomijane. Kod jest w [`src-tauri/src/crash_report.rs`](src-tauri/src/crash_report.rs).

## Budowanie

Potrzebne: Rust (stable), Node.js 22 i pnpm 10.

```sh
pnpm install
pnpm tauri build          # na Windows: src-tauri/target/release/hyperrust.exe
```

Na Linuksie, krzyżowo pod Windows:

```sh
cargo install cargo-xwin
pnpm build
cd src-tauri && cargo xwin build --release --target x86_64-pc-windows-msvc --features tauri/custom-protocol
```

Zwykły build nie aktualizuje się sam. Wydania na GitHubie buduje GitHub Actions (workflow „Wydanie”,
uruchamiany ręcznie z `main`): EXE, `latest.json` dla aktualizacji i atestacja pochodzenia pliku.
Każdy PR przechodzi testy, clippy i build na Windows (workflow „build”).

Własny serwer w sieci Tailscale (aktualizacje po każdej zmianie, zbieranie historii dyktowań do
strojenia promptu, codzienny ranking modeli post-processingu) jest opcjonalny:
[docs/wlasny-serwer.md](docs/wlasny-serwer.md).

## Struktura

```
src-tauri/crates/core   rdzeń bez Tauri: ustawienia, maszyna stanów skrótu, DSP audio, dostawcy STT,
                        post-processing, słownik, pomiar czasów, aktualizacje, saldo, ranking
                        (testy na nagranych odpowiedziach w tests/fixtures)
src-tauri/src           aplikacja: hook klawiatury, mikrofon (cpal), wklejanie, wskaźnik, zasobnik, updater
src/, *.html            okno ustawień i wskaźnik nagrywania (TypeScript bez frameworka, Vite)
scripts/                własny serwer (aktualizacje, historia, ranking) i zrzuty do README
```

- Testy i lint: `cd src-tauri && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`,
  frontend: `pnpm build` (z `tsc --noEmit`). Hook `.githooks/pre-push` uruchamia to samo
  (`git config core.hooksPath .githooks`).
- Narzędzia w `src-tauri/crates/core/examples/`: `smoke` (cała ścieżka na pliku WAV), `llm_bench`,
  `prompt_eval`, `catalog`, `balance`, `ranking`. Opis w [docs/szczegoly.md](docs/szczegoly.md).
- Ręczny test na Windows: [docs/windows-manual-test.md](docs/windows-manual-test.md).

## O autorze

HyperRust napisał **Jarosław Hartwich** ([github.com/jarx-dev](https://github.com/jarx-dev)).
To samo znajdziesz w programie: strona „Ogólne” → „O programie”.

Jeśli HyperRust Ci się przydaje, możesz [postawić mi kawę](https://buymeacoffee.com/jarx) ☕

<img src="docs/screenshots/about.png" width="640" alt="Strona Ogólne z sekcją O programie: autor, link do repozytorium i przycisk Postaw mi kawę">

## Licencja

[MIT](LICENSE). Kod możesz używać, zmieniać i rozpowszechniać, także komercyjnie.
