//! Constants of bsc's adaptive coder. Borrowed from libbsc 3.4.1, libbsc/coder/qlfc/qlfc_model.h,
//! Copyright (c) 2009-2026 Ilya Grebnov, Apache License 2.0 (see LICENSE-libbsc beside this file). Generated.
use super::Group;
pub const RANK_T: Group = Group { byte: [(291, 250), (154, 528)], state: [(1, 57), (-111, 31)], all: [(375, 163), (313, 639)], mixer: [(-41, 96), (53, 49)], learn: [20, 47, 27] };
pub const RANK_E: Group = Group { byte: [(61, 192), (200, 133)], state: [(-137, 17), (482, 40)], all: [(54, 1342), (578, 1067)], mixer: [(-11, 318), (144, 848)], learn: [49, 41, 40] };
pub const RANK_M: Group = Group { byte: [(-43, 69), (-36, 78)], state: [(-145, 18), (114, 24)], all: [(-2, 1119), (11, 1181)], mixer: [(-203, 20), (-271, 15)], learn: [263, 175, 17] };
pub const RANK_P: Group = Group { byte: [(17, 101), (1116, 246)], state: [(-99, 32), (318, 42)], all: [(22, 964), (-2, 1110)], mixer: [(-194, 21), (-129, 20)], learn: [480, 202, 17] };
pub const RUN_T: Group = Group { byte: [(139, 423), (244, 162)], state: [(-93, 34), (-4, 51)], all: [(275, 450), (-6, 579)], mixer: [(-68, 25), (1, 64)], learn: [15, 50, 78] };
pub const RUN_E: Group = Group { byte: [(165, 222), (30, 324)], state: [(-116, 31), (43, 45)], all: [(315, 857), (109, 867)], mixer: [(-14, 215), (61, 73)], learn: [35, 37, 42] };
pub const RUN_M: Group = Group { byte: [(84, 172), (37, 263)], state: [(-176, 14), (-141, 21)], all: [(2, 15), (-197, 20)], mixer: [(-27, 142), (-146, 27)], learn: [51, 44, 80] };
