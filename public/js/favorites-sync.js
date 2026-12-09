import { withTimeout, STEP_LIMITS } from './firebase-client.js';

/**
 * Ukládání oblíbených na pozadí (optimisticky, B1). Změna seznamu se projeví
 * hned (apply); odeslání běží za sebou, nejvýš jedno najednou, a vždy odešle
 * nejnovější seznam, takže rychlé dvojité ťuknutí nepošle dva závodící zápisy.
 *
 * Když odeslání selže, seznam se vrátí na poslední stav potvrzený serverem
 * (baseline) a zahodí se změny, které na něm ještě čekaly. Protože frontu
 * nepoužívá nikdo jiný, je čistá a dá se testovat s atrapou odeslání.
 *
 * @param {{ send: (list: object[]) => Promise<void>,
 *           apply: (list: object[]) => void,
 *           onFail: (error: Error) => void,
 *           sendLimit?: number }} deps
 *   send – uloží seznam na server (vyhodí chybu, když se nepovede),
 *   apply – překreslí stav na seznam (okamžitě i při vrácení zpět),
 *   onFail – řekne uživateli, že se uložení nepovedlo,
 *   sendLimit – časový limit odeslání (ms); visící požadavek by jinak držel frontu navždy.
 */
export function createFavoriteSync({ send, apply, onFail, sendLimit = STEP_LIMITS.read }) {
    let baseline = null;   // poslední seznam, o kterém ví server (před dávkou změn)
    let pending = null;    // nejnovější seznam, který ještě nebyl odeslán
    let inFlight = false;  // probíhá odeslání
    let changes = 0;       // počet změn od začátku; načtení ze serveru podle něj pozná, že je zastaralé

    /** Neodeslané ani odesílané změny nejsou. */
    const idle = () => !inFlight && pending === null;

    async function flush() {
        if (inFlight) return;
        inFlight = true;
        try {
            while (pending !== null) {
                const list = pending;
                pending = null;
                try {
                    await withTimeout(send(list), sendLimit);
                    baseline = list;
                } catch (error) {
                    // Vrátit na potvrzený stav a zahodit změny, které na něm stály
                    pending = null;
                    apply(baseline);
                    onFail(error);
                    return;
                }
            }
        } finally {
            inFlight = false;
        }
    }

    return {
        /**
         * Nastaví seznam hned a odešle ho na pozadí.
         * @param {object[]} list - nový seznam
         * @param {object[]} current - seznam před změnou (použije se jako návrat při chybě, když je fronta prázdná)
         */
        set(list, current) {
            changes++;
            if (idle()) baseline = current;
            pending = list;
            apply(list);
            flush();
        },
        /** Fronta je prázdná: načtený seznam ze serveru může přepsat stav. */
        idle,
        /** Počet změn; čtení ze serveru si ho zapamatuje před dotazem a použije jen když se nezměnil. */
        version: () => changes,
    };
}
