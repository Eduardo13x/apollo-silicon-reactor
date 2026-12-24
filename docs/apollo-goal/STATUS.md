# Apollo: evolucion por circuitos verificables

**Circuito activo: C0, integridad, seguridad y restauracion.**

El mandato de ejecucion es el documento de circuitos del 23 de diciembre de
2026. La vision sistemica del otro documento orienta el diseno; no autoriza
trabajo fuera de C0-C5. Orden: C0, C1, C2, C3, C4, C5, sin trabajos de
implementacion en circuitos posteriores mientras el activo siga abierto.

- Rama local: `goal/apollo-circuitos`.
- Checkpoint aprobado: `ba4958b253ebe9b4a00df21ef977f83ee60f2975`.
- Arbol original: `e8e131e9ec79083164b1421b0db48a011d6d7f05`; mismo
  arbol que el checkpoint. No habia cambios locales, archivos nuevos ni
  submodulos que agregar. `evaluate` nativo ya estaba en `3264e67`.
- Fase: criterios C0.1-C0.6 aprobados y congelados en `72737f8`. C0.6 y el
  WAL numerico de sysctl tienen implementacion y evidencia focal local.
  C0 completo sigue abierto.

## Siguiente paso

1. Los binarios del workspace compilaron. Pasaron 60 pruebas focales (dos de
   ellas requieren lectura de `kern.boottime` fuera del sandbox, sin sudo).
   No se ejecuto la suite completa ni una prueba de la maquina en Shadow.
2. C0.6: la proyeccion valida identidad y certificado antes de emitir el
   resultado; el prewarm lateral exige una proyeccion exitosa y la misma
   instancia de proceso. 99 pruebas focales positivas. Falta evaluacion
   reservada independiente.
3. C0.1-C0.5: el worker de sysctl numerico exige WAL v1 sincronizado antes
   del setter. El daemon encola recuperacion del mismo boot bajo Continuity.
   Ver [contrato](C0-SYSCTL-WAL.md) y [resultados](EVIDENCE.md). La prueba
   fisica y los escenarios reservados no se ejecutaron.
4. Siguiente: cubrir la repeticion de restauraciones NICE/Memlimit y
   completar el inventario/recibos de las familias restantes. I/O y QoS
   sin undo exacto siguen vetados; un veto no demuestra restauracion.
   No iniciar C1 ni acreditar C0 por resultados parciales.

Permisos: compilacion, pruebas y commits locales sin privilegios. No push,
merge, sudo, deploy ni inicio/reinicio del daemon instalado. Nuevas
dependencias, cambios de esquema persistido, Shadow en vivo, experimentos sobre
procesos y borrado de datos requieren autorizacion especifica. No recopilar
contenido privado. RSI no cambia privilegios, codigo, gates ni criterios.

Ver [GATES.md](GATES.md) y [EVIDENCE.md](EVIDENCE.md).
