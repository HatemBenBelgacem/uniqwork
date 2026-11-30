-- ANF-030 AK-17: Mandant „gesperrt“, wenn seine Migration beim Start fehlschlägt.
-- Die Fehlermeldung bleibt für den Betrieb erhalten; der Browser bekommt sie nie zu sehen.
ALTER TABLE mandant DROP CONSTRAINT mandant_status_check;
ALTER TABLE mandant ADD CONSTRAINT mandant_status_check
    CHECK (status IN ('wird_erstellt', 'bereit', 'fehler', 'gesperrt'));
ALTER TABLE mandant ADD COLUMN fehlermeldung TEXT;
