/* Compile an eight-bit incrementer without a host language runtime. */
#include "circtio.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char *bytes(uint64_t result, size_t *len) {
  *len = circtio_result_size(result);
  char *data = malloc(*len + 1);
  assert(data && circtio_result_copy(result, (uint8_t *)data, *len) == *len);
  data[*len] = 0;
  if (circtio_result_status(result)) fprintf(stderr, "%s\n", data);
  assert(circtio_result_status(result) == 0 && circtio_release(result));
  return data;
}

static char *query(uint64_t design, const char *op, const char *data, size_t *len) {
  uint64_t result = circtio_request(design, (const uint8_t *)op, strlen(op),
                                   (const uint8_t *)data, strlen(data));
  assert(result);
  return bytes(result, len);
}

/* Width inference happens
   during compilation, so the caller can leave the output unsized. */
static void typed_adder(uint64_t ctx) {
  const char *batch =
      "{\"format\":\"circt.construction.v2\",\"top\":\"Sum\","
      "\"modules\":[{\"name\":\"Sum\",\"items\":["
      "{\"op\":\"input\",\"name\":\"a\",\"type\":{\"kind\":\"uint\",\"width\":8}},"
      "{\"op\":\"input\",\"name\":\"b\",\"type\":{\"kind\":\"uint\",\"width\":8}},"
      "{\"op\":\"output\",\"name\":\"q\",\"type\":{\"kind\":\"uint\"}},"
      "{\"op\":\"prim\",\"name\":\"add\",\"args\":[0,1],\"loc\":[\"test.c\",7]}],"
      "\"body\":[{\"op\":\"connect\",\"dst\":2,\"src\":3}]}]}";
  uint64_t design = circtio_compile(ctx, CIRCTIO_BUILDER, (const uint8_t *)batch,
                                    strlen(batch), NULL, 0, 0);
  assert(design);
  size_t len;
  if (circtio_result_status(design)) free(bytes(design, &len));
  char *firrtl = query(design, "firrtl", "", &len);
  assert(strstr(firrtl, "FIRRTL version 7.0.0") && strstr(firrtl, "test.c 7:1"));
  free(firrtl);
  char *hw = query(design, "mlir", "", &len);
  assert(strstr(hw, "hw.module @Sum") && strstr(hw, "i9") && strstr(hw, "comb.add"));
  free(hw);
  char *bytecode = query(design, "bytecode", "", &len);
  assert(len > 4 && !memcmp(bytecode, "ML\xefR", 4));
  free(bytecode);
  assert(circtio_release(design));
}

int main(int argc, char **argv) {
  assert(argc == 2);
  const char *batch =
      "{\"format\":\"circt.construction.v2\",\"top\":\"Plus\","
      "\"modules\":[{\"name\":\"Plus\",\"items\":["
      "{\"op\":\"input\",\"name\":\"d\",\"type\":{\"kind\":\"uint\",\"width\":8}},"
      "{\"op\":\"output\",\"name\":\"q\",\"type\":{\"kind\":\"uint\",\"width\":8}},"
      "{\"op\":\"literal\",\"type\":{\"kind\":\"uint\",\"width\":8},\"value\":\"1\"},"
      "{\"op\":\"prim\",\"name\":\"add_wrap\",\"args\":[0,2]}],"
      "\"body\":[{\"op\":\"connect\",\"dst\":1,\"src\":3}]}]}";
  uint64_t ctx = circtio_context_create((const uint8_t *)argv[1], strlen(argv[1]));
  assert(ctx);
  typed_adder(ctx);
  uint64_t design = circtio_compile(ctx, CIRCTIO_BUILDER, (const uint8_t *)batch,
                                    strlen(batch), NULL, 0, 0);
  assert(design);
  size_t len;
  if (circtio_result_status(design)) free(bytes(design, &len));
  char *response = query(ctx, "build", batch, &len);
  assert(strstr(response, "\"construction\":\"circt.construction.v2\""));
  free(response);
  assert(circtio_release(ctx));
  char *source = query(design, "firrtl", "", &len);
  assert(strstr(source, "FIRRTL version 7.0.0"));
  assert(strstr(source, "circuit Plus") && strstr(source, "add("));
  free(source);
  char *hw = query(design, "mlir", "", &len);
  assert(strstr(hw, "hw.module @Plus") && strstr(hw, "comb.add"));
  uint64_t verifier = circtio_context_create((const uint8_t *)argv[1], strlen(argv[1]));
  assert(verifier);
  free(query(verifier, "check-tools", "mlir", &len));
  assert(!len);
  size_t verified_size;
  char *verified = query(verifier, "verified", hw, &verified_size);
  free(hw);
  assert(circtio_release(verifier));
  char *code = query(design, "bytecode", "", &len);
  assert(len > 4 && !memcmp(code,"ML\xefR",4));
  assert(verified_size == 64 + len && !memcmp(verified + 64, code, len));
  verified[64] = 0;
  char *metadata = query(design, "metadata", "", &len);
  assert(strlen(verified) == 64 && strstr(metadata, verified));
  free(metadata);
  free(verified);
  free(code);
  char *plan = query(design, "plan", "{\"backend\":\"interpreter\",\"target\":\"native\"}", &len);
  assert(len > 76 && !memcmp(plan, "RHDP\1\0\0\0", 8));
  free(plan);
  assert(circtio_release(design));
  assert(!circtio_request(design, NULL, 0, NULL, 0));
  puts("C builder, FIRRTL, hardware MLIR, bytecode and execution plan passed");
  return 0;
}
