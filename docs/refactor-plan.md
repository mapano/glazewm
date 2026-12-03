# Przegląd GlazeWM i plan refaktoryzacji

30 listopada 2026 r.

## Zakres i kierunek

Dalszy rozwój, lokalna weryfikacja i odbiór obejmują Windows.

Przegląd objął kod z gałęzi `develop` wraz z późniejszymi zmianami układów i IPC. Sprawdziłem podział siedmiu pakietów Rust, przepływ od zdarzeń i poleceń do Win32, zapis układu, obsługę pulpitów, IPC, watcher, skrypty PowerShell oraz CI i pakowanie. Szczegółowy przegląd skoncentrowałem na ścieżkach, które mogą zgubić okno, geometrię lub fokus.

Przebudowę warto prowadzić małymi zmianami, od testów regresji i granicy między modelem a systemem. Przed przeniesieniem logiki należy utrwalić zachowanie BSP i zwykłego tilingu, blokad układu, przypisań, Praca/Gry, starych plików YAML i zapisów układu oraz odpowiedzi IPC używanych przez zewnętrzne klienty.

## Ustalenia

| Priorytet | Ustalenie | Dowód lub status |
| --- | --- | --- |
| Wysoki | CI kompilowało kod bez wykonywania testów. Polecenie dla całego workspace kończyło się na pustej binarce testowej makr z błędem `STATUS_DLL_NOT_FOUND`. | Lokalny przebieg bazowy. Dodano osobny workflow i testy makr z perspektywy pakietu, który ich używa. |
| Wysoki | Szeregowe testy Windows dziedziczyły komunikat kończący poprzednią pętlę. Uruchomiona potem pętla kończyła się przed wykonaniem części callbacków. | Błędy testów kolejności i zagnieżdżonego dispatchu. Żądanie zatrzymania jest teraz adresowane do okna danej pętli. Dodano regresję dwóch pętli na jednym wątku. |
| Wysoki | Test monitora zakładał, że istnieje widoczne okno. Panika w wątku roboczym pozostawiała pętlę bez sygnału zakończenia. Osobny plik testowy platformy pomijał też moduły dostępne w bibliotece, m.in. test krzywej animacji. | Zawieszenie w lokalnym uruchomieniu. Wspólne wejście biblioteki i testów, a test monitora uruchamia się jawnie w sesji z pulpitem. |
| Wysoki | `WindowManager::transaction` kopiuje drzewo i część stanu, waliduje wynik, publikuje zdarzenia, obsługuje historię i wykonuje synchronizację. Błąd operacji przed zatwierdzeniem wycofuje stan. Błąd po zatwierdzeniu może wrócić do klienta po publikacji zdarzeń. | Przepływ w [wm.rs](../packages/wm/src/wm.rs). Trzeba utrwalić wynik ponawiania poleceń przed zmianą architektury. |
| Wysoki | [platform_sync.rs](../packages/wm/src/commands/general/platform_sync.rs) łączy wybór efektów, geometrię, widoczność, fokus, animacje i wywołania systemowe. Część zabezpieczeń Praca/Gry i natywnych odczytów jest omijana przez `cfg(test)`. | Kod i istniejące testy modelu. Brakuje wspólnego wykonawcy, który w testach potrafi zasymulować opóźnienie, błąd i zmianę pulpitu między odczytem a zapisem. |
| Wysoki | Rdzeń testów macOS odwołuje się do fixture kompilowanego tylko dla Windows. Dodatkowo makiety macOS wypełniają zerami struktury przechowujące zarządzane wskaźniki. | [main.rs](../packages/wm/src/main.rs), [test_utils.rs platformy](../packages/wm-platform/src/test_utils.rs). Osobny zakres CI dla macOS do czasu wymiany fixture i sprawdzenia rdzenia na macOS. |
| Wysoki | Przycięcie rozmiaru zakłada stałe minimum 1% na dziecko. Przy dużej liczbie rodzeństwa górna granica może spaść poniżej minimum. | [resize_tiling_container.rs](../packages/wm/src/commands/container/resize_tiling_container.rs). Benchmark tworzy BSP po przekroczeniu 100 okien. Granica płaskiego układu wymaga osobnej regresji i decyzji o zachowaniu. |
| Średni | `replace_container` używa sekwencji odłącz–dołącz, która może po drodze spłaszczyć rodzica. Przeniesienie do własnego potomka wymaga kontroli przed odłączeniem. | [replace_container.rs](../packages/wm/src/commands/container/replace_container.rs) i [move_container_within_tree.rs](../packages/wm/src/commands/container/move_container_within_tree.rs). Dodano kontrolę i regresję dla przeniesienia do siebie lub potomka. |
| Średni | [layout_memory.rs](../packages/wm/src/layout_memory.rs) łączy schemat pliku, dopasowanie żywych okien, przebudowę drzewa, historię oraz stan ponawiania operacji natywnych. | Podział odpowiedzialności pozwoli osobno testować dopasowanie i zgodność formatu pliku. |
| Średni | CLI łączy argumenty spacjami, serwer i konfiguracja rozbijają tekst po białych znakach, a `shell-exec` ma osobny parser. Klient IPC mylił ramkę Ping z odpowiedzią JSON. | Kod CLI, `AppCommand` i serwera. Poprawiono wydzielanie cytowanej ścieżki programu oraz Ping/Pong. Szersza zgodność argumentów ze spacjami wymaga testów protokołu. |
| Średni | Edytor przypisań interpretuje fragmenty YAML wyrażeniami regularnymi i zapisuje plik przez `WriteAllText`. Przyjmuje węższy format niż Rust. | [assign-focused-window.ps1](../resources/scripts/assign-focused-window.ps1), w tym odczyt listy inline przez parser JSON. Lokalny test istniejącego formatu zalicza się. |
| Średni | Watcher ma test sekwencji, ale odzyskiwanie korzysta głównie z uchwytów i przypisań natywnych. Skrypty integracyjne są związane z konkretną instalacją i konfiguracją. | [wm-watcher](../packages/wm-watcher/src/main.rs) oraz [skrypt przyjęcia okna](../resources/scripts/verify-delayed-admission.ps1). Potrzebny zestaw dla świeżej sesji i celowych awarii. |

## Zadania i etapy

| Etap | Zadanie | Zakres i warunek ukończenia |
| --- | --- | --- |
| 0 · Baza | **T01 · Lokalne uruchamianie testów** | **Zakończone.** Na Windows uruchamiamy cały workspace. Testy CLI, makr, formatu IPC, Ping/Pong, błędnego przeniesienia i pętli zdarzeń są częścią zwykłego przebiegu. [Oba runnery zaliczone](https://github.com/mapano/glazewm/actions/runs/46401490714). |
| 0 · Baza | **T02 · Fixture rzeczywistej sesji** | Runner i trzy scenariusze są przygotowane. Skrypty przyjmują ścieżkę do zbudowanego CLI, tworzą osobny profil WM i zapisują raport po sukcesie lub błędzie. Sprawdzenie kompilacji fixture i odmowy startu zaliczone. Do odbioru pozostaje przebieg natywny w odizolowanej sesji Windows. |
| 0 · Baza | **T03 · Sprawdzalny rdzeń na macOS** | **Zakończone.** Makiety macOS nie tworzą obiektów AppKit ani AX. Testy modelu i IPC działają także na macOS, a osobne przypadki sprawdzają ukrywanie przez DWM na Windows i przesuwanie okna poza widoczny obszar na macOS. Testy pakietu `wm` przeszły na macOS Intel. Kompilacja przeszła też dla Apple Silicon. [Zaliczony przebieg](https://github.com/mapano/glazewm/actions/runs/46408816262). |
| 1 · Model | **T04 · Jedno API modyfikacji drzewa** | **Zakończone.** Wspólne API sprawdza rodzica i aktualizuje połączenia, kolejność fokusu oraz proporcje. Regresje obejmują podmianę jedynego dziecka splitu, grupę 130 okien, blokadę układu, zagnieżdżone BSP i odrzucenie błędnego ruchu bez zmiany drzewa. Lokalnie na Windows przeszło 176 testów, dwa benchmarki release i test konfiguracji przypisań gier. [Testy CI zaliczone na Windows i macOS Intel](https://github.com/mapano/glazewm/actions/runs/46412006063). |
| 1 · Model | **T05 · Granica zatwierdzania i efektów** | **Zakończone.** Odrzucenie transakcji modelu zwraca `success: false`. Zatwierdzona operacja zwraca `success: true`, a przy zaległej synchronizacji także `data.syncPending: true`. `query layout-status` pokazuje bieżący stan. GlazeWM automatycznie ponawia efekty natywne. Regresje sprawdzają układ, konfigurację, zdarzenia i historię po odrzuceniu, zatwierdzeniu oraz ponowieniu. Lokalnie na Windows przeszło 181 testów i oba benchmarki release. [Testy CI zaliczone na Windows i macOS Intel](https://github.com/mapano/glazewm/actions/runs/46882400420). |
| 1 · Model | **T06 · Zapis układu i przywracanie** | **Zakończone.** Rozdzielono format zapisu, dopasowanie okien, plan odtworzenia i zapis pliku. Zapis v1 bez pól opcjonalnych daje tę samą kolejność i proporcje przed zmianami i po nich. Testy obejmują konflikt tożsamości, usunięty obszar roboczy, brakujący monitor, kilka opóźnionych okien i błąd tuż przed podmianą pliku. Lokalny zestaw Windows zaliczył 188 testów. |
| 2 · Platforma | **T07 · Wykonawca efektów natywnych** | **Zakończone.** Widoczność, geometria i fokus są planowane z modelu i wykonywane przez wspólny adapter Windows. Zmiana pulpitu może odłożyć operację bez zużycia próby. Testy obejmują opóźnienia, błędy odczytu i zapisu oraz nieaktualne potwierdzenia. Lokalny zestaw Windows zaliczył 192 testy. |
| 2 · Platforma | **T08 · Cykl życia okna, monitorów i Praca/Gry** | **Zakończone w lokalnym zestawie.** Wspólna obsługa okna rozpoznaje ukrycie przez aplikację, powrót i spóźnione zdarzenia zamknięcia. Zmiany monitorów aktualizują układ na Grach, a operacje na oknach czekają na Pracę. Testy obejmują zmianę DPI, odpięcie monitora, ponowne użycie uchwytu, usunięcie pulpitu Praca i cofnięcie przypisania gry. Lokalny zestaw Windows zaliczył 197 testów. Próby na rzeczywistych oknach są odłożone razem z T02. |
| 2 · Platforma | **T09 · Sprzątanie po zakończeniu i animacje** | **Zakończone w lokalnym zestawie.** Pętla Windows zwalnia zaległe zadania i uchwyty zdarzeń na właściwym wątku. Watcher sprawdza oznaczenie okna, przed ponowieniem potwierdza jego pulpit i czeka na proces WM po zerwaniu IPC. Testy obejmują awarię WM, lukę w subskrypcji, powrót Explorera, wyłączoną animację i błąd kompozytora. Lokalny zestaw Windows zaliczył 207 testów. Próby na rzeczywistej sesji są odłożone razem z T02. |
| 3 · Kontrakty | **T10 · Konfiguracja i edytor przypisań** | **Zakończone.** GlazeWM i edytor przypisań używają tej samej walidacji. Edytor zapisuje konfigurację atomowo i zachowuje kopię poprzedniego pliku. Testy obejmują starsze konfiguracje bez sekcji Gier, kolejność reguł, listy YAML w obu formach, równoległe zapisy oraz nieudane przeładowanie. Lokalny zestaw Windows zaliczył 218 testów. |
| 3 · Kontrakty | **T11 · CLI, IPC i watcher** | **Zakończone.** Transport IPC jest oddzielony od wykonania poleceń. CLI zachowuje cytowane argumenty, a klient IPC przechowuje wiadomości odebrane podczas oczekiwania na inną odpowiedź. Watcher po luce ponawia pobranie listy okien bez czekania na kolejne zdarzenie. Testy obejmują starsze wiadomości, kolejność odpowiedzi, zakończenie subskrypcji i odbudowę listy okien. Lokalny zestaw Windows zaliczył 228 testów. |
| 4 · Wydanie | **T12 · Pomiary i pakowanie** | **Zakończone po próbie lokalnej.** Przeszło 231 testów Windows i trzy benchmarki release. MSI 0.0.35 x64 zbudowano, odinstalowano i zainstalowano ponownie na dotychczasowym profilu. Konfiguracja i układy przetrwały, a uruchomiony GlazeWM odpowiedział na zapytanie CLI. Próby na czystym Windows i pomiary natywne odłożono wraz z T02. [Raport T12](t12-windows-verification.md). |

T07 powinno poprzedzić T08 i T09, żeby te scenariusze dało się zasymulować. Zgodność T10 i T11 należy potwierdzić przed T12.

## Jak ocenić zachowanie

| Scenariusz | Kryterium |
| --- | --- |
| Układ BSP i klasyczny | Po przeniesieniu, zmianie rozmiaru, przeciągnięciu i zamianie każde okno ma jednego rodzica. Fokus wskazuje istniejący element, a dodatnie proporcje sumują się do 1 w obrębie splitu. |
| Restart, opóźnione okno, wymiana monitora | Przywrócenie używa jednoznacznej tożsamości. Niepewne dopasowanie pozostawia okno w bieżącym miejscu. Zmiana monitorów zachowuje dostęp do okien i uwzględnia nowe DPI. |
| Fokus, widoczność, pauza | Opóźnione potwierdzenie nie przywraca starego fokusu ani układu. Jedna nieudana operacja nie anuluje pozostałych. Po wznowieniu model i widok systemu osiągają zgodny stan. |
| Praca i Gry | Gra trafia na docelowy pulpit. Przydzielone okno robocze wraca we właściwe miejsce. Reload, focus event i sprzątanie po awarii nie ściągają okien pracy na pulpit gier. |
| Konfiguracja, CLI i IPC | Poprawne starsze pliki i wiadomości działają. Błąd reloadu pozostawia ostatni poprawny stan. Po luce watcher pobiera snapshot i przyjmuje późniejsze zdarzenia. |
| Wydanie | Wynik obejmuje lokalne testy modelu na Windows, osobny raport z sesji Windows oraz pomiary release z opisem sprzętu i konfiguracji. |

## Bazowy wynik weryfikacji

| Sprawdzenie | Wynik lokalny |
| --- | --- |
| Windows x64, cały workspace | **171 zaliczonych, 0 nieudanych**. Domyślnie pominięto 2 benchmarki release, test wymagający widocznego okna i 16 przykładów oznaczonych `ignore`. |
| Windows ARM64 | `cargo check --workspace --all-targets --target aarch64-pc-windows-msvc` zakończył się poprawnie. Testy uruchomiono na Windows x64. |
| Benchmarki modelu, release | **2 zaliczone**. Przełączenie workspace'u z historią 50 wpisów miało P95 około 0,09 ms dla 10 okien, 0,62 ms dla 100 i 8,19 ms dla 250. Pomiar korzysta ze sztucznych okien. |
| Skrypty i fixture | Test zapisu przypisań przeszedł na tymczasowym YAML w PowerShell 7 i Windows PowerShell. Parser PowerShell przyjął 10 skryptów. Oba programy C# do scenariuszy natywnych skompilowały się. |
| Clippy i format | Clippy dla wszystkich pakietów i targetów skończył się z ostrzeżeniami. Zmodyfikowane pliki Rust przechodzą `rustfmt --check`. Globalny check formatu nadal zgłasza różnice w 26 plikach. |
| Pulpit i CI | Jawna próba testu monitora zakończyła się komunikatem `Window not found`. Sesja uruchomieniowa nie zwróciła widocznych okien. Przełączanie rzeczywistych pulpitów, sprzątanie po awarii, animacje GPU, instalator i macOS wymagają własnego przebiegu. YAML nowego workflow został lokalnie sparsowany. |

### T01 — uruchomienie CI

Na `nightly-2026-11-30` dwa przykłady dokumentacyjne `SubEnum` kończyły się błędem składni, bo zawierały atrybut bez deklaracji typu. Po uzupełnieniu przykładów cały workspace Windows zaliczył ponownie 171 testów. Na `x86_64-apple-darwin` sprawdzenie kompilacji wszystkich celów z zakresu workflow przeszło po dodaniu warunków platformowych do przykładów Win32.

Pierwszy przebieg utracił runnera macOS ARM64 z powodu braku dostępnych maszyn. Kolejny przebieg użył runnera `macos-15-intel`. [Pierwszy przebieg GitHub Actions](https://github.com/mapano/glazewm/actions/runs/46391520480)

Pierwsza próba na runnerze Intel zakończyła się kodem 101. Szczegółowy błąd był widoczny wyłącznie po zalogowaniu. Do workflow dodano podsumowanie błędu Cargo dla kolejnych niepowodzeń. Ponowne uruchomienie zaliczyło Windows i macOS Intel. [Udany przebieg GitHub Actions](https://github.com/mapano/glazewm/actions/runs/46401490714)

## Uruchamianie lokalne

W trakcie prac uruchamiamy testy lokalnie na Windows. Odnośniki do GitHub Actions dokumentują wcześniejsze przebiegi.

Na Windows:

```powershell
cargo test --workspace --locked --no-fail-fast
cargo build -p wm-cli --bin glazewm-cli --locked
./resources/scripts/test-game-assignment.ps1 -CliPath ./target/debug/glazewm-cli.exe
cargo test -p wm --release --locked release_benchmark -- --ignored --test-threads=1 --nocapture
cargo test -p wm-platform --locked nearest_display_on_live_desktop -- --ignored
```

Ostatnia komenda wymaga sesji z widocznym oknem aplikacji.

### T02 — scenariusze natywne Windows

W interaktywnej, przeznaczonej do testów maszynie Windows uruchom zbudowane binaria z jednego katalogu. Runner odmówi startu, gdy wykryje działający GlazeWM, watcher albo zajęty port IPC. Każdy scenariusz używa własnego `config.yaml`, logów i okna testowego. Scenariusz gier tworzy lub ponownie wykorzystuje pulpit o nazwie `GlazeWM Fixture Games` w tej sesji.

```powershell
cargo build --workspace --locked
$cli = './target/debug/glazewm-cli.exe'
./resources/scripts/verify-wm-session.ps1 -Scenario DelayedAdmission -CliPath $cli -IsolatedSession
./resources/scripts/verify-wm-session.ps1 -Scenario GameDesktop -CliPath $cli -IsolatedSession
./resources/scripts/verify-wm-session.ps1 -Scenario WatcherRecovery -CliPath $cli -IsolatedSession
```

Wynik każdej próby trafia do `out/wm-session-tests/<scenariusz>-<id>/result.json`. Test watchera kończy proces testowego WM po potwierdzeniu ukrycia okna i sprawdza, czy watcher przywrócił widoczność tego samego uchwytu. Tryb `-PrepareOnly` kompiluje fixture i generuje profil bez uruchamiania procesów. Automatyczne sprawdzenie przygotowania trzech profili i raportów odmowy działa także wtedy, gdy lokalny WM jest uruchomiony.

```powershell
./resources/scripts/test-wm-session-fixture.ps1 -CliPath $cli
```
