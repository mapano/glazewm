## Budowanie instalatora MSI

- Dla każdej budowy MSI używaj osobnego katalogu roboczego i osobnego cache kompilacji.
- Po udanej budowie sprawdź, czy paczka zawiera właściwe programy i wersję, a potem przenieś MSI do `out/`. Od razu usuń z `out/` wszystkie starsze instalatory GlazeWM dla tej architektury. W katalogu ma zostać tylko najnowszy sprawdzony MSI dla każdej architektury.
- Po każdej budowie, także nieudanej, usuń wykorzystany cache, kopię źródeł, pliki WiX i pliki wypakowane do weryfikacji. Posprzątaj też `out/`. Usuń zbędne paczki tymczasowe, pliki pośrednie i katalogi ze starszymi binariami. Zachowaj logi potrzebne do sprawdzenia wyniku lub diagnozy błędu.
- Przed skasowaniem katalogu sprawdź jego pełną ścieżkę i upewnij się, że należy do sprzątanego zadania.
