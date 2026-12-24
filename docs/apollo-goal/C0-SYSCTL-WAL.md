# C0: recuperacion durable del sysctl numerico

Alcance aprobado por Eduardo: implementacion y pruebas locales, sin sudo,
actuacion real, dependencias nuevas ni despliegue. Los gates congelados en
`72737f8` no cambian.

- Una entrada por clave autorizada, con ancho, preimagen inmediata, valor
  solicitado y preimagen inicial de la cadena que Apollo verifica como propia.
  Archivo separado v1 acotado, raiz 0600, mismo boot; no se migra LearnState.
- El mismo worker serial aplica y recupera, con un lock de archivo no
  bloqueante entre procesos. La aplicacion requiere escritura atomica y
  sincronizacion de archivo y directorio antes de la mutacion. Se revalida el
  plazo y la preimagen despues del fsync. Un error no genera `Applied`.
- En un nuevo daemon, una entrada es solo una obligacion de recuperacion.
  No se recupera en dry-run. Los intentos de arranque pasan por las defensas
  normales de Continuity y conservan la comprobacion de clave y rango. Una
  recuperacion interrumpe una solicitud nueva para esa clave, sin aplicar
  ambos cambios en un ciclo.
- No sobrescribir un tercer valor ni un ancho distinto. Si ya esta en la
  preimagen, no escribir. Un readback faltante, fuera de alcance o sin
  confirmacion conserva la obligacion. El kernel no tiene CAS para este uso:
  el match exacto es un test conservador, no prueba de propiedad si otro
  escritor puso el mismo valor o cambio el valor entre lectura y escritura.
- Una respuesta abandonada conserva la compensacion existente; el WAL cubre
  caidas y casos donde la compensacion no se pudo confirmar. No usar la copia
  anterior para resucitar una obligacion ya archivada.

Verificacion publica: archivos temporales y kernel simulado; caida/persistencia
antes y despues de escribir, llamada fuera de plazo, reinicio del worker,
reinicio del boot, cambios externos, restauracion repetida, valores y anchos
invalidos, corrupcion, symlink, falta de propietario y contencion. Sin acceso
al artefacto de evaluacion reservado.
