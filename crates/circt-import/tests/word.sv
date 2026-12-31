module Word #(parameter WIDTH = 4) (input logic [WIDTH-1:0] d, output logic [WIDTH-1:0] y);
  assign y = ~d;
endmodule
