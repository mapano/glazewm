# T12. Pomiary i pakowanie na Windows

## Pomiary release

Porównanie na Windows 11 IoT Enterprise 24H2 (26100), Ryzen 7 7800X3D, x64, z tym samym kompilatorem Rust `1.99.0-nightly (c4af71034 2026-07-06)`. Bazą jest `develop` z commitu `8c023513`, a wersją po zmianach `578842ec`. Benchmark przełączenia używa tej samej konfiguracji testowej, syntetycznych okien i 50 wpisów historii. Tabela pokazuje medianę P95 z trzech przebiegów każdej wersji, uruchamianych parami na zmianę.

| Okna | P95 przed | P95 po | Różnica |
| ---: | ---: | ---: | ---: |
| 10 | 0,113 ms | 0,090 ms | −20% |
| 50 | 0,356 ms | 0,378 ms | +6% |
| 100 | 0,677 ms | 0,680 ms | +0,5% |
| 250 | 9,071 ms | 9,396 ms | +4% |

Każdy przebieg wyemitował 600 zdarzeń i ten sam rozmiar danych dla danej liczby okien. Pierwsze porównanie wskazywało większy wzrost opóźnień. Kolejne trzy pary wykazały zmienność, np. przy 250 oknach P95 wynosiło od 9,07 do 9,37 ms dla bazy i od 9,22 do 10,24 ms dla wersji po zmianach. To pomiar przełączenia w modelu. Czas od polecenia do wyświetlenia okien przez Windows wymaga próby na osobnym pulpicie.

W jednosekundowej próbie bezczynnej pętli obsługi układu poprzedni timer wybudził ją 65 razy. Praca wewnątrz jego obsługi zajęła łącznie 0,154 ms. Pętla budzona terminami miała 0 wybudzeń i 0 ms pracy w tym samym scenariuszu. Licznik prób synchronizacji w testowym adapterze wyniósł zero. Pomiar obejmuje timer układu. Nadal działają okresowe sprawdzenia pulpitu Praca/Gry i sprzątanie. Pomiar wszystkich natywnych wywołań Windows oraz czasu pracy całego procesu jest otwarty.

Oba benchmarki modelu i benchmark bezczynności uruchamia polecenie:

```powershell
cargo test -p wm --release --locked release_benchmark -- --ignored --test-threads=1 --nocapture
```

Do porównań przełączenia można zastąpić filtr `release_benchmark` przez `workspace_release_benchmark` i wykonać polecenie w obu wersjach na tej samej maszynie.

## Sprawdzenia lokalne

| Sprawdzenie | Wynik |
| --- | --- |
| Cały workspace na Windows x64 | 231 zaliczonych, 0 błędów, 20 domyślnie pominiętych. Trzy benchmarki release uruchomiono osobno. |
| Skrypt edycji przypisań gier | Zaliczone starsze konfiguracje, obie składnie list YAML, cytowanie, zapis atomowy i odrzucanie niepoprawnych zmian. |
| Formatowanie | `cargo fmt --all --check` przeszło dla całego workspace. |
| Clippy | Wszystkie pakiety, cele i opcje skompilowały się z `-D clippy::correctness -D clippy::suspicious`. Pozostały ostrzeżenia, m.in. o stylu i deklaracjach niewykorzystanych zależności. |

## Pakiet podglądowy 0.0.35

Skrypt `resources/scripts/package-standalone.ps1` zbudował trzy programy x64 w trybie release z commitu `578842ec` i zapakował je przez WiX 4.0.6 z rozszerzeniem UI. Ścieżka robocza bez polskich znaków pozwoliła skompresować pliki. Po rozpakowaniu MSI sprawdzono trzy pliki po sumach SHA-256, architekturę i numery wersji. GlazeWM i CLI zwróciły `glazewm 0.0.35`. MSI zachowuje identyfikator aktualizacji wersji 0.0.34 i ma osobny identyfikator produktu. Pakiet podglądowy jest niepodpisany.

`out/GlazeWM-0.0.35-preview-x64.msi` ma sumę SHA-256 `312599299786ECD18DBAACD3C15676852B72C152F069D88A2A2156F6EDEDAE23`. Logi i sumy plików zapisano w `out/msi-0.0.35-x64-b8de2e71eb`. Katalog źródeł, cache, pliki pośrednie i MSI 0.0.34 usunięto. Do próby aktualizacji potrzebna będzie osobna kopia MSI 0.0.34.

## Odinstalowanie i ponowna instalacja 0.0.35

3 grudnia 2026 użytkownik odinstalował i ponownie zainstalował 0.0.35 na dotychczasowym profilu Windows. Po odinstalowaniu główny plik programu i wpis produktu w Windows były usunięte. Użytkownik potwierdził, że wpis autostartu zniknął. Odczyt rejestru przed reinstalacją potwierdził brak obu sprawdzanych wpisów GlazeWM.

Po reinstalacji proces GlazeWM i watcher działały, a CLI odczytało wersję `0.0.35`. Konfiguracja, zapisany układ, jego poprzednia kopia i dane pulpitów Praca/Gry były identyczne z kopiami wykonanymi przed odinstalowaniem. Kopię z pulpitu usunięto po weryfikacji.

Odczyt MSI pokazał, że oba wpisy autostartu zapisano w tabeli `RemoveRegistry`, której reguły dotyczą instalowania składnika. Pakiet nie zawiera osobnej akcji usuwania tych wpisów podczas odinstalowania. Wynik próby dotyczy sprawdzonego profilu Windows. [Dokumentacja Windows Installer](https://learn.microsoft.com/en-us/windows/win32/msi/removeregistryvalues-action).

## Sprawdzenia odłożone wraz z T02

T12 zamknięto po próbie lokalnej. Do osobnego przebiegu pozostają czysta instalacja, aktualizacja z 0.0.34 oraz pomiary wywołań natywnych i opóźnienia na rzeczywistych oknach. Na komputerze deweloperskim Windows Sandbox był niedostępny, a konto nie miało dostępu do Hyper-V.

1. W czystej sesji zainstaluj podgląd 0.0.35, uruchom GlazeWM i potwierdź wersję oraz działanie CLI przez IPC. Sprawdź, czy rzeczywiste okna trafiają do układu i zmieniają obszar roboczy.
2. Na osobnym punkcie kontrolnym zainstaluj 0.0.34 i sprawdź jego start. Zaktualizuj do 0.0.35 i sprawdź jeden wpis GlazeWM na liście aplikacji, wersję procesu i CLI oraz zachowanie konfiguracji.
3. Włącz autostart GlazeWM na koncie testowym i potwierdź, że wpis został zapisany. Odinstaluj 0.0.35 i sprawdź katalog programu, procesy, skróty, wpisy autostartu i wpis CLI w `PATH`. Zachowaj logi MSI i wynik próby wraz z informacją o wersji Windows.
4. W obu wersjach zmierz liczbę wywołań Windows, bezczynność i opóźnienie przełączenia na tym samym zestawie okien i przy tych samych ustawieniach animacji.
