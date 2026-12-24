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
- Fase: baseline focal medido; criterios C0 aprobados por Eduardo, listos
  para congelar en este commit. No se ha cambiado codigo productivo.

## Siguiente paso

1. Los binarios del workspace compilaron. Pasaron 60 pruebas focales (dos de
   ellas requieren lectura de `kern.boottime` fuera del sandbox, sin sudo).
   No se ejecuto la suite completa ni una prueba de la maquina en Shadow.
2. Congelar criterios y escenarios publicos de C0 en este commit, antes
   de modificar implementacion o pruebas.
3. Corregir las brechas demostradas siguiendo las rutas existentes. Validar
   con inyeccion local de fallos y replay; evaluacion reservada independiente.

Permisos: compilacion, pruebas y commits locales sin privilegios. No push,
merge, sudo, deploy ni inicio/reinicio del daemon instalado. Nuevas
dependencias, cambios de esquema persistido, Shadow en vivo, experimentos sobre
procesos y borrado de datos requieren autorizacion especifica. No recopilar
contenido privado. RSI no cambia privilegios, codigo, gates ni criterios.

Ver [GATES.md](GATES.md) y [EVIDENCE.md](EVIDENCE.md).
