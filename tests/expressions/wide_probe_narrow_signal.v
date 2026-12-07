module tb;
	reg [2:0] s3;
	reg [7:0] a;
	reg [7:0] b;
	reg [31:0] c;
	reg [32:0] d;
	reg [63:0] e;
	reg [69:0] f;
	integer i;

	initial begin
		s3 = $vogls_blackbox(3'b110);
		a = $vogls_blackbox(8'ha5);
		b = $vogls_blackbox(8'b1100_0110);
		c = $vogls_blackbox(32'hdead_beef);
		d = $vogls_blackbox(33'h1_400f_30f0);
		e = $vogls_blackbox(64'h0123_4567_89ab_cdef);
		f = $vogls_blackbox(70'h3f_0123_4567_89ab_cdef);

		// Constant offsets.
		$vogls_assert_eq(s3[0 +: 66], {63'bx, 3'b110});
		$vogls_assert_eq(a[0 +: 65], {57'bx, 8'ha5});
		$vogls_assert_eq(b[0 +: 65], {57'bx, 8'hc6});
		$vogls_assert_eq(b[3 +: 66], {61'bx, 5'h18});
		$vogls_assert_eq(c[4 +: 70], {42'bx, 28'hdeadbee});
		$vogls_assert_eq(d[1 +: 100], {68'bx, 32'ha0079878});
		$vogls_assert_eq(e[8 +: 80], {24'bx, 56'h0123456789abcd});
		$vogls_assert_eq(f[2 +: 90], {22'bx, 68'hfc048d159e26af37b});

		i = $vogls_blackbox(-70);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], {29'h000f30f0, 70'bx});
		$vogls_assert_eq(e[i +: 65], 65'bx);
		$vogls_assert_eq(f[i +: 128], {58'h123456789abcdef, 70'bx});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(-57);
		$vogls_assert_eq(a[i +: 65], {8'ha5, 57'bx});
		$vogls_assert_eq(b[i +: 66], {1'bx, 8'hc6, 57'bx});
		$vogls_assert_eq(c[i +: 70], {13'h1eef, 57'bx});
		$vogls_assert_eq(d[i +: 99], {9'bx, 33'h1400f30f0, 57'bx});
		$vogls_assert_eq(e[i +: 65], {8'hef, 57'bx});
		$vogls_assert_eq(f[i +: 128], {1'bx, 70'h3f0123456789abcdef, 57'bx});
		$vogls_assert_eq(s3[i +: 65], {5'bx, 3'b110, 57'bx});

		i = $vogls_blackbox(-44);
		$vogls_assert_eq(a[i +: 65], {13'bx, 8'ha5, 44'bx});
		$vogls_assert_eq(b[i +: 66], {14'bx, 8'hc6, 44'bx});
		$vogls_assert_eq(c[i +: 70], {26'h2adbeef, 44'bx});
		$vogls_assert_eq(d[i +: 99], {22'bx, 33'h1400f30f0, 44'bx});
		$vogls_assert_eq(e[i +: 65], {21'h0bcdef, 44'bx});
		$vogls_assert_eq(f[i +: 128], {14'bx, 70'h3f0123456789abcdef, 44'bx});
		$vogls_assert_eq(s3[i +: 65], {18'bx, 3'b110, 44'bx});

		i = $vogls_blackbox(-31);
		$vogls_assert_eq(a[i +: 65], {26'bx, 8'ha5, 31'bx});
		$vogls_assert_eq(b[i +: 66], {27'bx, 8'hc6, 31'bx});
		$vogls_assert_eq(c[i +: 70], {7'bx, 32'hdeadbeef, 31'bx});
		$vogls_assert_eq(d[i +: 99], {35'bx, 33'h1400f30f0, 31'bx});
		$vogls_assert_eq(e[i +: 65], {34'h389abcdef, 31'bx});
		$vogls_assert_eq(f[i +: 128], {27'bx, 70'h3f0123456789abcdef, 31'bx});
		$vogls_assert_eq(s3[i +: 65], {31'bx, 3'b110, 31'bx});

		i = $vogls_blackbox(-18);
		$vogls_assert_eq(a[i +: 65], {39'bx, 8'ha5, 18'bx});
		$vogls_assert_eq(b[i +: 66], {40'bx, 8'hc6, 18'bx});
		$vogls_assert_eq(c[i +: 70], {20'bx, 32'hdeadbeef, 18'bx});
		$vogls_assert_eq(d[i +: 99], {48'bx, 33'h1400f30f0, 18'bx});
		$vogls_assert_eq(e[i +: 65], {47'h456789abcdef, 18'bx});
		$vogls_assert_eq(f[i +: 128], {40'bx, 70'h3f0123456789abcdef, 18'bx});
		$vogls_assert_eq(s3[i +: 65], {44'bx, 3'b110, 18'bx});

		i = $vogls_blackbox(-5);
		$vogls_assert_eq(a[i +: 65], {52'bx, 8'ha5, 5'bx});
		$vogls_assert_eq(b[i +: 66], {53'bx, 8'hc6, 5'bx});
		$vogls_assert_eq(c[i +: 70], {33'bx, 32'hdeadbeef, 5'bx});
		$vogls_assert_eq(d[i +: 99], {61'bx, 33'h1400f30f0, 5'bx});
		$vogls_assert_eq(e[i +: 65], {60'h123456789abcdef, 5'bx});
		$vogls_assert_eq(f[i +: 128], {53'bx, 70'h3f0123456789abcdef, 5'bx});
		$vogls_assert_eq(s3[i +: 65], {57'bx, 3'b110, 5'bx});

		i = $vogls_blackbox(8);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], {46'bx, 24'hdeadbe});
		$vogls_assert_eq(d[i +: 99], {74'bx, 25'h1400f30});
		$vogls_assert_eq(e[i +: 65], {9'bx, 56'h0123456789abcd});
		$vogls_assert_eq(f[i +: 128], {66'bx, 62'h3f0123456789abcd});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(21);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], {59'bx, 11'h6f5});
		$vogls_assert_eq(d[i +: 99], {87'bx, 12'ha00});
		$vogls_assert_eq(e[i +: 65], {22'bx, 43'h0091a2b3c4d});
		$vogls_assert_eq(f[i +: 128], {79'bx, 49'h1f8091a2b3c4d});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(34);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {35'bx, 30'h0048d159});
		$vogls_assert_eq(f[i +: 128], {92'bx, 36'hfc048d159});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(47);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {48'bx, 17'h00246});
		$vogls_assert_eq(f[i +: 128], {105'bx, 23'h7e0246});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(60);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {61'bx, 4'h0});
		$vogls_assert_eq(f[i +: 128], {118'bx, 10'h3f0});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(73);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], 65'bx);
		$vogls_assert_eq(f[i +: 128], 128'bx);
		$vogls_assert_eq(s3[i +: 65], 65'bx);

`ifndef __VOGLS__TWO_VALUE_LOGIC
		// The same with x/z bits.
		s3 = $vogls_blackbox(3'b1x0);
		a = $vogls_blackbox(8'ha5);
		b = $vogls_blackbox(8'b1z0x_0110);
		c = $vogls_blackbox(32'hdead_bxef);
		d = $vogls_blackbox(33'h1_z00f_x0f0);
		e = $vogls_blackbox(64'h0123_4567_89ab_zdef);
		f = $vogls_blackbox(70'h3f_0123_4x67_89ab_cdef);

		// Constant offsets.
		$vogls_assert_eq(s3[0 +: 66], {63'bx, 1'b1, 1'bx, 1'b0});
		$vogls_assert_eq(a[0 +: 65], {57'bx, 8'ha5});
		$vogls_assert_eq(b[0 +: 65], {57'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6});
		$vogls_assert_eq(b[3 +: 66], {61'bx, 1'b1, 1'bz, 1'b0, 1'bx, 1'b0});
		$vogls_assert_eq(c[4 +: 70], {42'bx, 20'hdeadb, 4'bx, 4'he});
		$vogls_assert_eq(d[1 +: 100], {68'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 11'h078});
		$vogls_assert_eq(e[8 +: 80], {24'bx, 48'h0123456789ab, 4'bz, 4'hd});
		$vogls_assert_eq(f[2 +: 90], {22'bx, 26'h3f01234, 4'bx, 38'h19e26af37b});

		i = $vogls_blackbox(-70);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], {1'bz, 12'h00f, 4'bx, 12'h0f0, 70'bx});
		$vogls_assert_eq(e[i +: 65], 65'bx);
		$vogls_assert_eq(f[i +: 128], {14'h1234, 4'bx, 40'h6789abcdef, 70'bx});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(-57);
		$vogls_assert_eq(a[i +: 65], {8'ha5, 57'bx});
		$vogls_assert_eq(b[i +: 66], {1'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6, 57'bx});
		$vogls_assert_eq(c[i +: 70], {1'b1, 4'bx, 8'hef, 57'bx});
		$vogls_assert_eq(d[i +: 99], {9'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 12'h0f0, 57'bx});
		$vogls_assert_eq(e[i +: 65], {8'hef, 57'bx});
		$vogls_assert_eq(f[i +: 128], {1'bx, 26'h3f01234, 4'bx, 40'h6789abcdef, 57'bx});
		$vogls_assert_eq(s3[i +: 65], {5'bx, 1'b1, 1'bx, 1'b0, 57'bx});

		i = $vogls_blackbox(-44);
		$vogls_assert_eq(a[i +: 65], {13'bx, 8'ha5, 44'bx});
		$vogls_assert_eq(b[i +: 66], {14'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6, 44'bx});
		$vogls_assert_eq(c[i +: 70], {14'h2adb, 4'bx, 8'hef, 44'bx});
		$vogls_assert_eq(d[i +: 99], {22'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 12'h0f0, 44'bx});
		$vogls_assert_eq(e[i +: 65], {5'h0b, 4'bz, 12'hdef, 44'bx});
		$vogls_assert_eq(f[i +: 128], {14'bx, 26'h3f01234, 4'bx, 40'h6789abcdef, 44'bx});
		$vogls_assert_eq(s3[i +: 65], {18'bx, 1'b1, 1'bx, 1'b0, 44'bx});

		i = $vogls_blackbox(-31);
		$vogls_assert_eq(a[i +: 65], {26'bx, 8'ha5, 31'bx});
		$vogls_assert_eq(b[i +: 66], {27'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6, 31'bx});
		$vogls_assert_eq(c[i +: 70], {7'bx, 20'hdeadb, 4'bx, 8'hef, 31'bx});
		$vogls_assert_eq(d[i +: 99], {35'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 12'h0f0, 31'bx});
		$vogls_assert_eq(e[i +: 65], {18'h389ab, 4'bz, 12'hdef, 31'bx});
		$vogls_assert_eq(f[i +: 128], {27'bx, 26'h3f01234, 4'bx, 40'h6789abcdef, 31'bx});
		$vogls_assert_eq(s3[i +: 65], {31'bx, 1'b1, 1'bx, 1'b0, 31'bx});

		i = $vogls_blackbox(-18);
		$vogls_assert_eq(a[i +: 65], {39'bx, 8'ha5, 18'bx});
		$vogls_assert_eq(b[i +: 66], {40'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6, 18'bx});
		$vogls_assert_eq(c[i +: 70], {20'bx, 20'hdeadb, 4'bx, 8'hef, 18'bx});
		$vogls_assert_eq(d[i +: 99], {48'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 12'h0f0, 18'bx});
		$vogls_assert_eq(e[i +: 65], {31'h456789ab, 4'bz, 12'hdef, 18'bx});
		$vogls_assert_eq(f[i +: 128], {40'bx, 26'h3f01234, 4'bx, 40'h6789abcdef, 18'bx});
		$vogls_assert_eq(s3[i +: 65], {44'bx, 1'b1, 1'bx, 1'b0, 18'bx});

		i = $vogls_blackbox(-5);
		$vogls_assert_eq(a[i +: 65], {52'bx, 8'ha5, 5'bx});
		$vogls_assert_eq(b[i +: 66], {53'bx, 1'b1, 1'bz, 1'b0, 1'bx, 4'h6, 5'bx});
		$vogls_assert_eq(c[i +: 70], {33'bx, 20'hdeadb, 4'bx, 8'hef, 5'bx});
		$vogls_assert_eq(d[i +: 99], {61'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 12'h0f0, 5'bx});
		$vogls_assert_eq(e[i +: 65], {44'h123456789ab, 4'bz, 12'hdef, 5'bx});
		$vogls_assert_eq(f[i +: 128], {53'bx, 26'h3f01234, 4'bx, 40'h6789abcdef, 5'bx});
		$vogls_assert_eq(s3[i +: 65], {57'bx, 1'b1, 1'bx, 1'b0, 5'bx});

		i = $vogls_blackbox(8);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], {46'bx, 20'hdeadb, 4'bx});
		$vogls_assert_eq(d[i +: 99], {74'bx, 1'b1, 4'bz, 12'h00f, 4'bx, 4'h0});
		$vogls_assert_eq(e[i +: 65], {9'bx, 48'h0123456789ab, 4'bz, 4'hd});
		$vogls_assert_eq(f[i +: 128], {66'bx, 26'h3f01234, 4'bx, 32'h6789abcd});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(21);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], {59'bx, 11'h6f5});
		$vogls_assert_eq(d[i +: 99], {87'bx, 1'b1, 4'bz, 7'h00});
		$vogls_assert_eq(e[i +: 65], {22'bx, 43'h0091a2b3c4d});
		$vogls_assert_eq(f[i +: 128], {79'bx, 26'h3f01234, 4'bx, 19'h33c4d});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(34);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {35'bx, 30'h0048d159});
		$vogls_assert_eq(f[i +: 128], {92'bx, 26'h3f01234, 4'bx, 6'h19});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(47);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {48'bx, 17'h00246});
		$vogls_assert_eq(f[i +: 128], {105'bx, 23'h7e0246});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(60);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], {61'bx, 4'h0});
		$vogls_assert_eq(f[i +: 128], {118'bx, 10'h3f0});
		$vogls_assert_eq(s3[i +: 65], 65'bx);

		i = $vogls_blackbox(73);
		$vogls_assert_eq(a[i +: 65], 65'bx);
		$vogls_assert_eq(b[i +: 66], 66'bx);
		$vogls_assert_eq(c[i +: 70], 70'bx);
		$vogls_assert_eq(d[i +: 99], 99'bx);
		$vogls_assert_eq(e[i +: 65], 65'bx);
		$vogls_assert_eq(f[i +: 128], 128'bx);
		$vogls_assert_eq(s3[i +: 65], 65'bx);
`endif
	end
endmodule
