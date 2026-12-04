# GlazeWM 0.0.37 Preview

- `general.managed_monitors` ogranicza zarządzanie oknami i obszarami roboczymi do wybranych monitorów. Pusta lista (`[]`) obejmuje wszystkie wykryte ekrany. W Windows można użyć identyfikatora sprzętowego, ścieżki urządzenia albo nazwy monitora. Na macOS lista przyjmuje identyfikatory UUID ekranów.
- Po przeładowaniu konfiguracji GlazeWM zwalnia okna na wykluczonych monitorach. Dopóki żaden z wybranych monitorów nie jest podłączony, GlazeWM czeka na jeden z nich.
- `general.game_desktop.preferred_monitor` wskazuje ekran docelowy dla rozpoznanych gier uruchamianych na zarządzanym ekranie. Po odłączeniu monitora docelowego wracają zwykłe reguły pulpitu Gry.

Przykład konfiguracji dla ultrawide o identyfikatorze `DELA28A`.

```yaml
general:
  managed_monitors: ['DELA28A']
```
