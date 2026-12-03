# GlazeWM 0.0.36 Preview

- `general.game_desktop.routing_monitors` pozwala wybrać monitory, z których pełnoekranowe gry mają trafiać na pulpit Gry. Lista przyjmuje `primary`, identyfikatory sprzętowe monitorów i ścieżki urządzeń Windows. Bez tego ustawienia przenoszenie działa na wszystkich monitorach. Pusta lista wyłącza automatyczne przenoszenie z każdego monitora.
- Rozpoznane gry na monitorach spoza listy pozostają na bieżącym pulpicie Windows poza układem GlazeWM. Dotyczy to również nowych okien gier przed przejściem na pełny ekran oraz rozpoznanego okna Steam Big Picture.
- Scenariusze testowe Windows do opóźnionego wykrywania okien, przełączania Praca/Gry i odzyskiwania okien przez watcher korzystają z osobnej konfiguracji i zapisują raport z przebiegu. Instrukcje są w [planie refaktoryzacji](refactor-plan.md#t02--scenariusze-natywne-windows).
