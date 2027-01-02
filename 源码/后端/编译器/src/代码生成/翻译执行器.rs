// 文件: 后端/编译器/src/代码生成/翻译执行器.rs
// 职责: 底层表示 → Cranelift IR → 目标文件，完整支持结构体/数组/函数调用（含参数传递）和DWARF调试信息

use cranelift_codegen::ir::{types, AbiParam, InstBuilder, MemFlags, Signature, StackSlotData, StackSlotKind, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, Variable};
use cranelift_module::{DataDescription, Linkage, Module};
use cranelift_object::ObjectModule;
use target_lexicon::Triple;

use frontend::底层表示::{
    指令集::{操作码, 操作码可抛, 操作数, 三地址码, 终止指令},
    模块结构::{底层表示模块 as 底层模块类型, 底层表示函数},
};
use base::值类型::{标签_整数, 标签_小数, 标签_逻辑, 标签_句柄, 标签_空值, 标签_函数指针};

/// 帧释放清单（数据段）命名序号：保证每个函数一份**唯一**数据段名（重复名会让 `declare_data` 报错）。
static 帧释放清单序号: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 统一值表示：每个局部 = (标签, 载荷) 双槽 i64，与运行时 运行时值 / 智语言_堆操作 / 智语言_系统调用 同一套语言。
use crate::代码生成::编译器;



/// 由各指令臂自行负责「慢路径设置异常位置 + 注入异常检查」的 opcode 白名单。
/// 这些 opcode 在指令臂内生成运行时标签守卫的原生快路径（不抛异常，故不设位置不注入检查），
/// 只有慢路径（类型不匹配/溢出/除零/非整数等）才设置异常位置、调用 base 并注入检查。
/// 契约：该集合是 `操作码可抛` 的子集（见本文件测试 `由指令臂处理异常集合为可抛子集`）。
pub(crate) fn 由指令臂处理异常(码: &操作码) -> bool {
    matches!(
        码,
        操作码::加法 | 操作码::减法 | 操作码::乘法 | 操作码::除法
            | 操作码::整除 | 操作码::取余 | 操作码::取负
            | 操作码::等于 | 操作码::不等于
            | 操作码::小于 | 操作码::大于 | 操作码::小于等于 | 操作码::大于等于
            | 操作码::位与 | 操作码::位或 | 操作码::异或 | 操作码::位非 | 操作码::左移 | 操作码::右移
            | 操作码::逻辑与 | 操作码::逻辑或 | 操作码::逻辑非
    )
}

#[derive(Clone, Copy)]
enum 数值算术种类 {
    加法,
    减法,
    乘法,
}

#[derive(Clone, Copy)]
enum 二元整数位种类 {
    位与,
    位或,
    异或,
    左移,
    右移,
}

impl 编译器 {
    /// 静态已知整数特化的保守启用条件：
    ///   · 单基本块、终止于返回（无控制流合并/循环回边）；
    ///   · 指令仅含 加载/存储/加/减/乘（无调用、无指针/引用、无闭包、无其他可能改变标签的运算）。
    /// 任一不满足即整函数保持原有运行时类型分派，语义零变化。
    fn 可启用静态整数特化(底层表示函数: &底层表示函数) -> bool {
        if 底层表示函数.基本块列表.len() != 1 { return false; }
        let 基本块 = &底层表示函数.基本块列表[0];
        if !matches!(基本块.终止指令, 终止指令::返回(_)) { return false; }
        基本块.指令列表.iter().all(|指令| matches!(
            指令.操作码,
            操作码::加载 | 操作码::存储 | 操作码::加法 | 操作码::减法 | 操作码::乘法
        ))
    }

    fn 操作数静态整数(&self, 操作数: &操作数) -> bool {
        match 操作数 {
            操作数::立即整数(_) => true,
            操作数::局部变量(索引) => self.静态已知整数.contains(索引),
            _ => false,
        }
    }

    fn 记录局部整数状态(&mut self, 结果: &操作数, 是整数: bool) {
        if let 操作数::局部变量(索引) = 结果 {
            if 是整数 {
                self.静态已知整数.insert(*索引);
            } else {
                self.静态已知整数.remove(索引);
            }
        }
    }

    fn 指令可静态整数化(&self, 指令: &三地址码) -> bool {
        if !self.静态整数特化 { return false; }
        let 右 = 指令.操作数2.as_ref();
        self.操作数静态整数(&指令.操作数1)
            && 右.map(|o| self.操作数静态整数(o)).unwrap_or(false)
    }

    /// 静态已知两侧均为整数标签时的短路径：原生整数溢出指令；无溢出直接产出结果，
    /// 溢出时回退 base C ABI `智语言_整数算术`（单一真相，base 改溢出语义时自动跟随）。
    fn 发射静态整数算术(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        堆操作索引: usize,
    ) -> Result<(), String> {
        let 左载荷 = self.操作数转值(构建器, &指令.操作数1)?;
        let 右操作数 = 指令.操作数2.as_ref().unwrap_or(&操作数::无);
        let 右载荷 = self.操作数转值(构建器, 右操作数)?;
        let (结果值, 溢出) = match 堆操作索引 {
            base::堆操作::堆_加法 => 构建器.ins().sadd_overflow(左载荷, 右载荷),
            base::堆操作::堆_减法 => 构建器.ins().ssub_overflow(左载荷, 右载荷),
            _ => 构建器.ins().smul_overflow(左载荷, 右载荷),
        };
        let 溢出了 = 构建器.ins().icmp_imm(cranelift_codegen::ir::condcodes::IntCC::NotEqual, 溢出, 0);
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.append_block_param(合并块, types::I64);
        构建器.ins().brif(溢出了, 慢块, &[], 合并块, &[结果值]);
        构建器.switch_to_block(慢块);
        self.发射设置异常位置(构建器, 模块)?;
        let 慢结果 = self.整数算术快速(构建器, 模块, 堆操作索引, 左载荷, 右载荷)?;
        self.注入异常检查(构建器, 模块)?;
        构建器.ins().jump(合并块, &[慢结果]);
        构建器.switch_to_block(合并块);
        let 结果载荷 = 构建器.block_params(合并块)[0];
        let 整数标签 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        self.存储值对(构建器, &指令.结果, 整数标签, 结果载荷);
        self.记录局部整数状态(&指令.结果, true);
        Ok(())
    }

    /// 发射 `智语言_设置异常位置(指针, 长度)`：异常位置文本按内容去重后嵌入只读数据段，
    /// 运行时只存 (指针, 长度) 不复制字符串（零分配）。仅在慢路径/可抛调用前调用。
    fn 发射设置异常位置(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
    ) -> Result<(), String> {
        let Some(位置文本) = self.当前异常位置文本.clone() else { return Ok(()); };
        if 位置文本.is_empty() { return Ok(()); }
        let (数据标识, 长度) = if let Some((标识, 长度)) = self.异常位置表.get(&位置文本).copied() {
            (标识, 长度)
        } else {
            let 数据名 = format!("智语言异常位置_{}", self.异常位置计数);
            self.异常位置计数 += 1;
            let mut 描述 = DataDescription::new();
            描述.set_align(8);
            描述.define(位置文本.as_bytes().to_vec().into_boxed_slice());
            let 标识 = 模块
                .declare_data(&数据名, Linkage::Local, false, false)
                .map_err(|e| format!("声明异常位置数据 {} 失败: {}", 数据名, e))?;
            模块
                .define_data(标识, &描述)
                .map_err(|e| format!("定义异常位置数据 {} 失败: {}", 数据名, e))?;
            let 长度 = 位置文本.len() as i64;
            self.异常位置表.insert(位置文本.clone(), (标识, 长度));
            (标识, 长度)
        };
        let 全局值 = 模块.declare_data_in_func(数据标识, &mut 构建器.func);
        let 指针 = 构建器.ins().global_value(types::I64, 全局值);
        let 长度值 = 构建器.ins().iconst(types::I64, 长度);
        let 设置函数 = self.取异常函数(模块, "智语言_设置异常位置")?;
        let 调用 = 模块.declare_func_in_func(设置函数, &mut 构建器.func);
        构建器.ins().call(调用, &[指针, 长度值]);
        Ok(())
    }

    /// 发射一次慢路径动态堆操作：设置异常位置 → 调 base `智语言_堆操作` 写回结果 → 注入异常检查。
    fn 发射慢路径堆操作(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        堆操作索引: usize,
    ) -> Result<(), String> {
        self.发射设置异常位置(构建器, 模块)?;
        self.编译堆操作(构建器, 模块, 指令, 堆操作索引)?;
        self.注入异常检查(构建器, 模块)?;
        Ok(())
    }

    /// 加法/减法/乘法：整数标签守卫的原生快路径（溢出检测，溢出回退 base 统一真相）；
    /// 非整数或溢出走慢路径（设置异常位置 + 运行时堆操作 + 注入异常检查）。
    fn 发射整数算术快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        种类: 数值算术种类,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 均整数 = 构建器.ins().band(左是整数, 右是整数);

        let 快速块 = 构建器.create_block();
        let 无溢出块 = 构建器.create_block();
        let 运行时块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(均整数, 快速块, &[], 运行时块, &[]);

        // 快速路径：整数标签 + 原生溢出指令；溢出时回退 base 统一真相（当前 wrapping 语义不变）
        构建器.switch_to_block(快速块);
        let (结果值, 溢出) = match 种类 {
            数值算术种类::加法 => 构建器.ins().sadd_overflow(左载荷, 右载荷),
            数值算术种类::减法 => 构建器.ins().ssub_overflow(左载荷, 右载荷),
            数值算术种类::乘法 => 构建器.ins().smul_overflow(左载荷, 右载荷),
        };
        let 溢出了 = 构建器.ins().icmp_imm(IntCC::NotEqual, 溢出, 0);
        构建器.ins().brif(溢出了, 运行时块, &[], 无溢出块, &[]);
        构建器.switch_to_block(无溢出块);
        self.存储值对(构建器, &指令.结果, 标签_整数值, 结果值);
        构建器.ins().jump(合并块, &[]);

        // 慢路径：非整数标签 / 整数溢出 → 运行时统一实现
        构建器.switch_to_block(运行时块);
        self.发射设置异常位置(构建器, 模块)?;
        let (运行标签, 运行载荷) = match 种类 {
            数值算术种类::加法 => self.运行时加法(构建器, 模块, 左标签, 左载荷, 右标签, 右载荷)?,
            数值算术种类::减法 => self.运行时减法(构建器, 模块, 左标签, 左载荷, 右标签, 右载荷)?,
            数值算术种类::乘法 => self.运行时乘法(构建器, 模块, 左标签, 左载荷, 右标签, 右载荷)?,
        };
        self.存储值对(构建器, &指令.结果, 运行标签, 运行载荷);
        self.注入异常检查(构建器, 模块)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        self.记录局部整数状态(&指令.结果, false);
        Ok(())
    }

    /// 除法（整数/小数任意数值标签组合）：两侧均为数值标签且除数非零时原生 f64 除法
    /// （结果恒为 小数，与 base `堆_除法` 的 `as f64` / `fdiv` 逐位一致）；非数值或除数为零
    /// （含 -0.0，f64 比较 0.0 为相等）走慢路径 base 统一实现（抛「除零异常」/ 保持既有语义）。
    fn 发射数值除法快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 标签_小数值 = 构建器.ins().iconst(types::I64, 标签_小数 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 左是小数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_小数值);
        let 左是数值 = 构建器.ins().bor(左是整数, 左是小数);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 右是小数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_小数值);
        let 右是数值 = 构建器.ins().bor(右是整数, 右是小数);
        let 均数值 = 构建器.ins().band(左是数值, 右是数值);

        // 双侧统一成 f64：整数经 fcvt_from_sint 转换，小数按位解释。
        let 左整数小数 = 构建器.ins().fcvt_from_sint(types::F64, 左载荷);
        let 左按位小数 = 构建器.ins().bitcast(types::F64, MemFlags::new(), 左载荷);
        let 左小数值 = 构建器.ins().select(左是整数, 左整数小数, 左按位小数);
        let 右整数小数 = 构建器.ins().fcvt_from_sint(types::F64, 右载荷);
        let 右按位小数 = 构建器.ins().bitcast(types::F64, MemFlags::new(), 右载荷);
        let 右小数值 = 构建器.ins().select(右是整数, 右整数小数, 右按位小数);
        let 零小数 = 构建器.ins().f64const(0.0);
        let 除数非零 = 构建器.ins().fcmp(FloatCC::NotEqual, 右小数值, 零小数);
        let 可快 = 构建器.ins().band(均数值, 除数非零);

        let 快块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(可快, 快块, &[], 慢块, &[]);

        构建器.switch_to_block(快块);
        let 商 = 构建器.ins().fdiv(左小数值, 右小数值);
        let 商位 = 构建器.ins().bitcast(types::I64, MemFlags::new(), 商);
        self.存储值对(构建器, &指令.结果, 标签_小数值, 商位);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射设置异常位置(构建器, 模块)?;
        let (运行标签, 运行载荷) = self.运行时除法(构建器, 模块, 左标签, 左载荷, 右标签, 右载荷)?;
        self.存储值对(构建器, &指令.结果, 运行标签, 运行载荷);
        self.注入异常检查(构建器, 模块)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        // 除法结果恒为 小数：修正 当前局部变量表，避免下游混合运算把 f64 位模式当整数传入运行时。
        self.记录结果类型(&指令.结果, frontend::底层表示::类型定义::底层表示类型::小数64);
        Ok(())
    }

    /// 数值比较（等于/不等于/小于/大于/小于等于/大于等于）：整数对/小数对原生比较（结果 逻辑 0/1，
    /// 满足双模铁律 `uextend(I64)` 后入槽），其余类型/混合标签走慢路径 base 深度比较。
    fn 发射数值比较快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        整数比较: cranelift_codegen::ir::condcodes::IntCC,
        小数比较: cranelift_codegen::ir::condcodes::FloatCC,
        慢堆操作: usize,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 标签_小数值 = 构建器.ins().iconst(types::I64, 标签_小数 as i64);
        let 标签_逻辑值 = 构建器.ins().iconst(types::I64, 标签_逻辑 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 双整数 = 构建器.ins().band(左是整数, 右是整数);
        let 左是小数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_小数值);
        let 右是小数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_小数值);
        let 双小数 = 构建器.ins().band(左是小数, 右是小数);

        let 快整数块 = 构建器.create_block();
        let 判小数块 = 构建器.create_block();
        let 快小数块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(双整数, 快整数块, &[], 判小数块, &[]);
        构建器.switch_to_block(判小数块);
        构建器.ins().brif(双小数, 快小数块, &[], 慢块, &[]);

        构建器.switch_to_block(快整数块);
        let 整结果 = 构建器.ins().icmp(整数比较, 左载荷, 右载荷);
        let 整值 = 构建器.ins().uextend(types::I64, 整结果);
        self.存储值对(构建器, &指令.结果, 标签_逻辑值, 整值);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(快小数块);
        let 左小数值 = 构建器.ins().bitcast(types::F64, MemFlags::new(), 左载荷);
        let 右小数值 = 构建器.ins().bitcast(types::F64, MemFlags::new(), 右载荷);
        let 小结果 = 构建器.ins().fcmp(小数比较, 左小数值, 右小数值);
        let 小值 = 构建器.ins().uextend(types::I64, 小结果);
        self.存储值对(构建器, &指令.结果, 标签_逻辑值, 小值);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射慢路径堆操作(构建器, 模块, 指令, 慢堆操作)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        Ok(())
    }

    /// 整数位运算快路径（标签均为整数时原生；否则慢路径 base 抛类型错误）。
    fn 发射整数位运算快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        种类: 二元整数位种类,
        慢堆操作: usize,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 均整数 = 构建器.ins().band(左是整数, 右是整数);
        let 快速块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(均整数, 快速块, &[], 慢块, &[]);

        构建器.switch_to_block(快速块);
        let 结果 = match 种类 {
            二元整数位种类::位与 => 构建器.ins().band(左载荷, 右载荷),
            二元整数位种类::位或 => 构建器.ins().bor(左载荷, 右载荷),
            二元整数位种类::异或 => 构建器.ins().bxor(左载荷, 右载荷),
            二元整数位种类::左移 => {
                let 位移量 = 构建器.ins().band_imm(右载荷, 63);
                构建器.ins().ishl(左载荷, 位移量)
            }
            二元整数位种类::右移 => {
                let 位移量 = 构建器.ins().band_imm(右载荷, 63);
                构建器.ins().sshr(左载荷, 位移量)
            }
        };
        self.存储值对(构建器, &指令.结果, 标签_整数值, 结果);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射慢路径堆操作(构建器, 模块, 指令, 慢堆操作)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        Ok(())
    }

    /// 逻辑运算（与/或/非）：与 base `真值` 逐位等价的原生实现
    /// （真值 = 标签为 逻辑 或 整数 且 整数载荷 != 0；其余标签为假），不产生异常。
    fn 发射逻辑运算原生(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
        一元: bool,
        是或: bool,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let 标签_逻辑值 = 构建器.ins().iconst(types::I64, 标签_逻辑 as i64);
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 左是逻辑 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_逻辑值);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 左是数值标签 = 构建器.ins().bor(左是逻辑, 左是整数);
        let 左非零 = 构建器.ins().icmp_imm(IntCC::NotEqual, 左载荷, 0);
        let 左真值 = 构建器.ins().band(左是数值标签, 左非零);
        let 结果 = if 一元 {
            构建器.ins().bxor_imm(左真值, 1)
        } else {
            let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
                构建器,
                模块,
                指令.操作数2.as_ref().unwrap_or(&操作数::无),
            )?;
            let 右是逻辑 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_逻辑值);
            let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
            let 右是数值标签 = 构建器.ins().bor(右是逻辑, 右是整数);
            let 右非零 = 构建器.ins().icmp_imm(IntCC::NotEqual, 右载荷, 0);
            let 右真值 = 构建器.ins().band(右是数值标签, 右非零);
            if 是或 {
                构建器.ins().bor(左真值, 右真值)
            } else {
                构建器.ins().band(左真值, 右真值)
            }
        };
        let 值 = 构建器.ins().uextend(types::I64, 结果);
        self.存储值对(构建器, &指令.结果, 标签_逻辑值, 值);
        Ok(())
    }

    /// 整除（`%%`）：整数标签原生快路径（除零与 i64::MIN %% -1 走慢路径，其余 sdiv/srem + floor 修正）；
    /// 非整数/除零/边界走慢路径（设置位置 → base 抛除零异常或小数 floor → 注入异常检查）。
    fn 发射整数整除快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 均整数 = 构建器.ins().band(左是整数, 右是整数);
        let 快块 = 构建器.create_block();
        let 非零块 = 构建器.create_block();
        let 计算块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(均整数, 快块, &[], 慢块, &[]);

        构建器.switch_to_block(快块);
        let 除零 = 构建器.ins().icmp_imm(IntCC::Equal, 右载荷, 0);
        构建器.ins().brif(除零, 慢块, &[], 非零块, &[]);
        构建器.switch_to_block(非零块);
        let 最小值 = 构建器.ins().iconst(types::I64, i64::MIN);
        let 负一 = 构建器.ins().iconst(types::I64, -1);
        let 左是边界 = 构建器.ins().icmp(IntCC::Equal, 左载荷, 最小值);
        let 右是边界 = 构建器.ins().icmp(IntCC::Equal, 右载荷, 负一);
        let 边界 = 构建器.ins().band(左是边界, 右是边界);
        构建器.ins().brif(边界, 慢块, &[], 计算块, &[]);
        构建器.switch_to_block(计算块);
        let 商 = 构建器.ins().sdiv(左载荷, 右载荷);
        let 余 = 构建器.ins().srem(左载荷, 右载荷);
        let 余非零 = 构建器.ins().icmp_imm(IntCC::NotEqual, 余, 0);
        let 余负 = 构建器.ins().icmp_imm(IntCC::SignedLessThan, 余, 0);
        let 除负 = 构建器.ins().icmp_imm(IntCC::SignedLessThan, 右载荷, 0);
        let 异号 = 构建器.ins().bxor(余负, 除负);
        let 需减一 = 构建器.ins().band(余非零, 异号);
        let 商减一 = 构建器.ins().iadd_imm(商, -1);
        let 商结果 = 构建器.ins().select(需减一, 商减一, 商);
        self.存储值对(构建器, &指令.结果, 标签_整数值, 商结果);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射设置异常位置(构建器, 模块)?;
        let (运行标签, 运行载荷) = self.运行时整除(构建器, 模块, 左标签, 左载荷, 右标签, 右载荷)?;
        self.存储值对(构建器, &指令.结果, 运行标签, 运行载荷);
        self.注入异常检查(构建器, 模块)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        self.记录结果类型(&指令.结果, frontend::底层表示::类型定义::底层表示类型::整数64);
        Ok(())
    }

    /// 取余（`%`）：整数标签原生快路径（欧几里得非负余数；除零与 MIN%-1 走慢路径），
    /// 其余走慢路径 base（小数 rem_euclid / 除零异常）。
    fn 发射整数取余快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (左标签, 左载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let (右标签, 右载荷) = self.取操作数标签与值_含字符串(
            构建器,
            模块,
            指令.操作数2.as_ref().unwrap_or(&操作数::无),
        )?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 左是整数 = 构建器.ins().icmp(IntCC::Equal, 左标签, 标签_整数值);
        let 右是整数 = 构建器.ins().icmp(IntCC::Equal, 右标签, 标签_整数值);
        let 均整数 = 构建器.ins().band(左是整数, 右是整数);
        let 快块 = 构建器.create_block();
        let 非零块 = 构建器.create_block();
        let 计算块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(均整数, 快块, &[], 慢块, &[]);

        构建器.switch_to_block(快块);
        let 除零 = 构建器.ins().icmp_imm(IntCC::Equal, 右载荷, 0);
        构建器.ins().brif(除零, 慢块, &[], 非零块, &[]);
        构建器.switch_to_block(非零块);
        let 最小值 = 构建器.ins().iconst(types::I64, i64::MIN);
        let 负一 = 构建器.ins().iconst(types::I64, -1);
        let 左是边界 = 构建器.ins().icmp(IntCC::Equal, 左载荷, 最小值);
        let 右是边界 = 构建器.ins().icmp(IntCC::Equal, 右载荷, 负一);
        let 边界 = 构建器.ins().band(左是边界, 右是边界);
        构建器.ins().brif(边界, 慢块, &[], 计算块, &[]);
        构建器.switch_to_block(计算块);
        let 余 = 构建器.ins().srem(左载荷, 右载荷);
        let 余负 = 构建器.ins().icmp_imm(IntCC::SignedLessThan, 余, 0);
        let 除负 = 构建器.ins().icmp_imm(IntCC::SignedLessThan, 右载荷, 0);
        let 除取反 = 构建器.ins().ineg(右载荷);
        let 除绝对值 = 构建器.ins().select(除负, 除取反, 右载荷);
        let 余加绝对值 = 构建器.ins().iadd(余, 除绝对值);
        let 余结果 = 构建器.ins().select(余负, 余加绝对值, 余);
        self.存储值对(构建器, &指令.结果, 标签_整数值, 余结果);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射慢路径堆操作(构建器, 模块, 指令, base::堆操作::堆_取余)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        // 取余结果类型跟随操作数：任一操作数为小数→小数64，否则→整数64。
        let 左是否小数 = match &指令.操作数1 {
            操作数::立即小数(_) => true,
            操作数::局部变量(i) => matches!(
                self.当前局部变量表.get(*i),
                Some(frontend::底层表示::类型定义::底层表示类型::小数64)
            ),
            _ => false,
        };
        let 右操作数 = 指令.操作数2.as_ref().unwrap_or(&操作数::无);
        let 右是否小数 = match 右操作数 {
            操作数::立即小数(_) => true,
            操作数::局部变量(i) => matches!(
                self.当前局部变量表.get(*i),
                Some(frontend::底层表示::类型定义::底层表示类型::小数64)
            ),
            _ => false,
        };
        let 结果类型 = if 左是否小数 || 右是否小数 {
            frontend::底层表示::类型定义::底层表示类型::小数64
        } else {
            frontend::底层表示::类型定义::底层表示类型::整数64
        };
        self.记录结果类型(&指令.结果, 结果类型);
        Ok(())
    }

    /// 取负：整数标签原生 ineg（与 base wrapping_neg 等价）、小数标签原生 fneg，其余慢路径 base。
    fn 发射取负快慢路径(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        指令: &三地址码,
    ) -> Result<(), String> {
        use cranelift_codegen::ir::condcodes::IntCC;
        let (标签, 载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
        let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
        let 标签_小数值 = 构建器.ins().iconst(types::I64, 标签_小数 as i64);
        let 是整数 = 构建器.ins().icmp(IntCC::Equal, 标签, 标签_整数值);
        let 是小数 = 构建器.ins().icmp(IntCC::Equal, 标签, 标签_小数值);
        let 整数块 = 构建器.create_block();
        let 判小数块 = 构建器.create_block();
        let 小数块 = 构建器.create_block();
        let 慢块 = 构建器.create_block();
        let 合并块 = 构建器.create_block();
        构建器.ins().brif(是整数, 整数块, &[], 判小数块, &[]);
        构建器.switch_to_block(判小数块);
        构建器.ins().brif(是小数, 小数块, &[], 慢块, &[]);

        构建器.switch_to_block(整数块);
        let 负整数 = 构建器.ins().ineg(载荷);
        self.存储值对(构建器, &指令.结果, 标签_整数值, 负整数);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(小数块);
        let 小数值 = 构建器.ins().bitcast(types::F64, MemFlags::new(), 载荷);
        let 负小数 = 构建器.ins().fneg(小数值);
        let 负小数值 = 构建器.ins().bitcast(types::I64, MemFlags::new(), 负小数);
        self.存储值对(构建器, &指令.结果, 标签_小数值, 负小数值);
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(慢块);
        self.发射慢路径堆操作(构建器, 模块, 指令, base::堆操作::堆_取负)?;
        构建器.ins().jump(合并块, &[]);

        构建器.switch_to_block(合并块);
        self.记录结果类型(&指令.结果, frontend::底层表示::类型定义::底层表示类型::整数64);
        Ok(())
    }

    pub(crate) fn 编译函数(&mut self, 模块: &mut ObjectModule, 底层表示函数: &底层表示函数, 函数索引: usize, 底层模块: &底层模块类型) -> Result<(), String> {
        self.变量映射.clear();
        self.下一变量序号 = 底层表示函数.形参列表.len() * 2;
        self.基本块映射.clear();
        self.当前函数调试信息.clear();
        self.当前局部变量表 = 底层表示函数.局部变量表.clone();
        // 每个函数独立：清空缓冲栈槽池（Cranelift 栈槽属于当前 FunctionBuilder），
        // 并按保守条件启用静态已知整数特化（仅单基本块、仅有 加载/存储/加/减/乘）。
        self.缓冲槽池.clear();
        self.缓冲槽游标 = 0;
        self.静态已知整数.clear();
        self.静态整数特化 = Self::可启用静态整数特化(底层表示函数);
        if self.静态整数特化 {
            for &索引 in &底层表示函数.形参局部索引 {
                if matches!(
                    底层表示函数.局部变量表.get(索引),
                    Some(frontend::底层表示::类型定义::底层表示类型::整数64)
                ) {
                    self.静态已知整数.insert(索引);
                }
            }
        }
        self.当前块标识符 = 0;
        self.当前异常目标 = frontend::底层表示::模块结构::异常目标::无;
        // ⚡双模式⚡ 异常位置兜底：前端多数指令 `调试位置=None`，而 base 构造异常时要消费
        //   thread-local「当前源码位置」⇒ 不预置就会得到**空位置**（与解释模式「指令偏移 N」分歧）。
        //   函数入口先给「源路径:0:0」（明确表达"行号未知"），遇到带位置的指令立即更新。
        //   ⚡双模式⚡ 2026-11：源路径与解释模式同源（取模块首条带 文件路径 的指令位置），
        //   不再用底层模块名（恒为「主程序」）⇒ 两模式兜底文本都是「同一源路径:0:0」。
        let 源路径 = 底层模块.函数列表.iter()
            .flat_map(|f| f.基本块列表.iter())
            .flat_map(|b| b.指令列表.iter())
            .filter_map(|i| i.调试位置.as_ref())
            .find(|p| !p.文件路径.is_empty())
            .map(|p| p.文件路径.clone())
            .unwrap_or_else(|| 底层模块.模块名.clone());
        self.当前异常位置文本 = Some(format!("{}:0:0", 源路径));
        self.异常返回块 = None;
        self.当前sret指针 = None;
        // 【初始化方法标记已彻底移除（2026-09-21 · A2 收口）】初始化 = 普通方法、无返回值
        //   （实例由创建表达式产出）⇒ 无值 `返回` 与其他函数完全同源，无按函数类型的特判。



        // 记录函数调试信息
        let 函数起始偏移 = self.调试信息.函数调试信息.len() as u32;

        // 统一值表示 ABI：每个参数 = (标签 i64, 载荷 i64) 两个 i64；返回值同理。
        let mut 签名 = Signature::new(CallConv::triple_default(&Triple::host()));
        for (_, 类型) in &底层表示函数.形参列表 {
            let _ = 类型;
            签名.params.push(AbiParam::new(types::I64));
            签名.params.push(AbiParam::new(types::I64));
        }
        // ⚡双模式⚡ D5 修复：非空返回改用 sret 指针（见第一遍声明说明），返回 void。
        // 单一真相源 = 函数返回类型 映射（HTTP 处理器已在第一遍被覆盖为非空占位），
        // 必须查映射表而非 底层表示函数.返回类型（后者仍是源码声明的 空值）。
        let 函数返回类型 = self.函数返回类型.get(&函数索引)
            .cloned()
            .unwrap_or_else(|| 底层表示函数.返回类型.clone());
        if 函数返回类型 != frontend::底层表示::类型定义::底层表示类型::空值
        {
            签名.params.insert(0, AbiParam::new(types::I64));
        }

        // 复用第一遍预声明的 FuncId（匿名函数已获唯一符号名），避免按空名二次声明冲突。
        let 函数标识 = *self.函数名映射.get(&函数索引)
            .ok_or_else(|| format!("未找到预声明函数 {}", 函数索引))?;

        let mut 上下文 = Context::new();
        上下文.func.signature = 签名.clone();
        let mut 构建上下文 = std::mem::take(&mut self.函数构建上下文);
        let mut 构建器 = FunctionBuilder::new(&mut 上下文.func, &mut 构建上下文);
        let 入口块 = 构建器.create_block();
        构建器.append_block_params_for_function_params(入口块);
        构建器.switch_to_block(入口块);

        // ⚡双模式⚡: 若模块含全局变量，为当前函数生成全局数据区的 GlobalValue 句柄，
        // 供 操作数执行器.取全局基址 经 global_value 取址、读写跨函数持久区。
        self.全局全局值 = None;
        if let Some(数据标识) = self.全局数据标识 {
            let 全局值 = 模块.declare_data_in_func(数据标识, &mut 构建器.func);
            self.全局全局值 = Some(全局值);
        }

        // 🆕 方案A：字符串常量静态区 GlobalValue（供 分配字符串常量句柄 取段内地址）
        self.字符串常量全局值 = None;
        if let Some(数据标识) = self.字符串常量数据标识 {
            let 全局值 = 模块.declare_data_in_func(数据标识, &mut 构建器.func);
            self.字符串常量全局值 = Some(全局值);
        }

        // D5 修复：非空返回函数有前置 sret 指针参数（块参数索引 0），用户参数从索引 1 起。
        // 单一真相源 = 函数返回类型 映射（见上方签名处同一逻辑），必须查映射表。
        let 有返回值 = 函数返回类型 != frontend::底层表示::类型定义::底层表示类型::空值;
        let 形参偏移 = if 有返回值 { 1 } else { 0 };
        if 有返回值 {
            let 块参数 = 构建器.block_params(入口块);
            self.当前sret指针 = Some(块参数[0]);
        }
        // ⚡双模式⚡ D5 修复：参数在前端 局部变量表 中的真实索引由 形参局部索引 给出
        // （前端按下标顺序推入：保留位→全局变量→形参→临时变量，形参并不在表末尾）。
        // 变量映射 key 必须用此前端索引 k，与 取变量(k) 一致；块参数索引仍用枚举 i
        // （对应签名中参数位置，sret 之后）。
        for (i, _) in 底层表示函数.形参列表.iter().enumerate() {
            let k = 底层表示函数.形参局部索引[i];
            let 标签变量 = Variable::from_u32((k * 2) as u32);
            let 载荷变量 = Variable::from_u32((k * 2 + 1) as u32);
            构建器.declare_var(标签变量, types::I64);
            构建器.declare_var(载荷变量, types::I64);
            self.变量映射.insert(k, (标签变量, 载荷变量));
            let 块参数 = 构建器.block_params(入口块);
            let 标签值 = 块参数[形参偏移 + i * 2];
            let 载荷值 = 块参数[形参偏移 + i * 2 + 1];
            构建器.def_var(标签变量, 标签值);
            构建器.def_var(载荷变量, 载荷值);
        }

        // 为每个 底层表示基本块 创建独立的 Cranelift 块（入口块不复用，避免块切换断定）。
        for 底层表示基本块 in &底层表示函数.基本块列表 {
            let Cranelift基本块 = 构建器.create_block();
            self.基本块映射.insert(底层表示基本块.标识符, Cranelift基本块);
        }

        // ⚡双模式⚡ Stage 7：创建"异常提前返回块"（待处理异常未被捕获时由此提前返回）。
        // ★必须先于 prologue 登记 self.异常返回块（失控递归防护调用 注入异常检查 需引用其作为跳转目标），
        // 但块内指令延后到 seal 入口块之后填充，避免提前 emit 干扰入口块参数声明。
        let 异常返回块 = 构建器.create_block();
        self.异常返回块 = Some(异常返回块);

        // 入口块以无条件跳转进入第一个基本块（填充入口块，满足 Cranelift 块终止要求）。
        let 首块 = self.基本块映射[&底层表示函数.基本块列表[0].标识符];
        构建器.switch_to_block(入口块);
        // ⚡FFI⚡: 仅入口函数 prologue 注入外部函数注册调用（填充运行时注册表）
        if Some(函数索引) == self.入口函数索引 {
            self.发射外部函数注册(&mut 构建器, 模块, 底层模块)?;
            // 🆕 2026-08-19 阶段二：回调桥注册独立于 FFI 外部函数——HTTP 处理器（147）
            // 统一经 执行后台用户函数 → 用户函数调用器 调度，无 `外部:` 块的纯 HTTP 程序
            // 也必须注册回调桥，否则处理器返回空值 → 500。z_shim_* 仅在有外部函数（shim 已链接）时引用。
            let 有外部函数 = !底层模块.外部函数列表.is_empty();
            self.发射回调桥注册(&mut 构建器, 模块, 有外部函数)?;
            // ── 失控递归防护：把深度上限覆盖为编译器侧同源值（与解释模式阈值对齐）──
            self.编译设置调用深度上限(&mut 构建器, 模块)?;
            // 🆕 阶段 3a（2026-09-23）**编译侧全局变量表入根**：把 (全局区基址, 槽数) 注册给 base，
            //   使**根枚举**覆盖"只被全局变量引用的对象" ⇒ 与解释模式（② 全局变量表）**口径同构**（J2），
            //   并防止 `智语言_内存兜底清扫` 开启时误收全局可达对象。
            //   ⚠ 仅入口函数发一次（跨函数共用同一数据区）；base 侧按 (基址,槽数) 去重 ⇒ 幂等 ✓
            //   ⚠ 必须在 `self.全局全局值` 已生成之后（见本函数前段 declare_data_in_func）✓
            self.发射全局表注册(&mut 构建器, 模块, 底层模块)?;
        }
        // 🆕 统一帧契约（UFC）2026-09-22：建立**影子块**并压入**编译帧链**。
        //   ★必须早于任何可能提前返回的调用：`编译递增调用深度` 经 `注入异常检查` 可能跳到「异常提前返回块」，
        //     而该路径会弹出一帧 ⇒ 若压栈晚于它，将发生「少压多弹」⇒ 帧链错位。
        self.建立影子帧(&mut 构建器, 模块, 底层表示函数)?;
        // 合并版 prologue：一次 C ABI 完成「递增调用深度（超限抛栈溢出）+ 压入异常调用栈（零分配）」，
        // 其后注入异常检查（栈溢出可被捕获）。与下方 4 处 `编译离开函数帧` 严格配对。
        self.编译进入函数帧(&mut 构建器, 模块, &底层表示函数.名称)?;
        构建器.ins().jump(首块, &[]);
        // 显式 seal 入口块，确保后继块 use_var 能从入口块解析参数变量值。
        构建器.seal_block(入口块);

        // 填充"异常提前返回块"：非空返回函数返回 (0,0)（标签_空值），空值函数无返回值。
        if 有返回值 {
            构建器.switch_to_block(异常返回块);
            // D5 修复：非空返回异常提前返回 (0,0)=标签_空值，经 sret 指针写入 16 字节栈槽后返回 void。
            if let Some(sret) = self.当前sret指针 {
                let 零 = 构建器.ins().iconst(types::I64, 0);
                构建器.ins().store(MemFlags::new(), 零, sret, 0);
                构建器.ins().store(MemFlags::new(), 零, sret, 8);
            }
            // 🆕 统一帧契约（UFC）：异常提前返回同样必须**弹出编译帧**（与 prologue 压栈配对）
            self.弹出影子帧(&mut 构建器, 模块)?;
            // 异常提前返回路径配对离开函数帧（弹调用栈 + 递减深度）
            self.编译离开函数帧(&mut 构建器, 模块)?;
            构建器.ins().return_(&[]);
        } else {
            构建器.switch_to_block(异常返回块);
            // 🆕 统一帧契约（UFC）：异常提前返回同样必须**弹出编译帧**（与 prologue 压栈配对）
            self.弹出影子帧(&mut 构建器, 模块)?;
            // 异常提前返回路径配对离开函数帧（弹调用栈 + 递减深度）
            self.编译离开函数帧(&mut 构建器, 模块)?;
            构建器.ins().return_(&[]);
        }

        for 底层表示基本块 in &底层表示函数.基本块列表 {
            let Cranelift基本块 = self.基本块映射[&底层表示基本块.标识符];
            self.当前块标识符 = 底层表示基本块.标识符;
            self.当前异常目标 = 底层表示基本块.异常目标;
            构建器.switch_to_block(Cranelift基本块);
            for 指令 in &底层表示基本块.指令列表 {
                self.翻译指令(&mut 构建器, 指令, 模块)?;
            }
            self.翻译终止指令(&mut 构建器, 模块, &底层表示基本块.终止指令)?;
        }

        构建器.seal_all_blocks();
        构建器.finalize();
        self.函数构建上下文 = 构建上下文;

        // 记录函数结束偏移
        let 函数结束偏移 = self.调试信息.函数调试信息.len() as u32;
        self.调试信息.添加函数(
            底层表示函数.名称.clone(),
            函数起始偏移,
            函数结束偏移,
        );
        // 将指令位置信息关联到函数
        if let Some(函数调试) = self.调试信息.函数调试信息.last_mut() {
            函数调试.指令位置列表 = self.当前函数调试信息.clone();
        }

        模块
            .define_function(函数标识, &mut 上下文)
            .map_err(|e| format!("定义函数【{}】失败: {:#?}", 底层表示函数.名称, e))?;
        Ok(())
    }

    pub(crate) fn 翻译指令(
        &mut self,
        构建器: &mut FunctionBuilder,
        指令: &三地址码,
        模块: &mut ObjectModule,
    ) -> Result<(), String> {
        // 缓冲栈槽按单条 LIR 指令复用：指令内同步运行时调用的输入/输出缓冲
        // 只在本次调用期间存活，指令结束即失效，下一条指令可复用同一槽位。
        self.缓冲槽游标 = 0;
        // 记录DWARF调试位置信息
        if let Some(ref 位置) = 指令.调试位置 {
            let 当前偏移 = self.当前函数调试信息.len() as u32;
            self.当前函数调试信息.push((
                当前偏移,
                位置.行号 as u32,
                位置.列号 as u32,
            ));
        }

        // 异常统一位置：在会抛 opcode 前把「路径:行:列」注入运行时 thread-local，
        // 随后的 智语言_抛出异常_值 / 智语言_抛出异常 消费它构造异常 位置 字段，
        // 实现双模式异常位置一致（解释模式经 调试信息表+模块路径 反查，同等效果）。
        //
        // ⚡双模式⚡ 2026-11-16：原实现只在 `指令.调试位置.is_some()` 时注入，而前端多数指令
        //   的 `调试位置` 为 `None`（如系统调用 `转整数`）⇒ base 构造的异常位置为空串，
        //   与解释模式（回退「指令偏移 N」）分歧。现改为「最近一次已知位置」：
        //   · 指令自带位置 ⇒ 更新并注入；
        //   · 否则只要该 opcode **可抛**（单一真相表 `操作码可抛`）⇒ 注入最近位置
        //     （函数入口已兜底「模块名:0:0」，保证非空）。
        if let Some(ref 位置) = 指令.调试位置 {
            if !位置.文件路径.is_empty() {
                self.当前异常位置文本 =
                    Some(format!("{}:{}:{}", 位置.文件路径, 位置.行号, 位置.列号));
            }
        }
        let 自带位置 = 指令
            .调试位置
            .as_ref()
            .map_or(false, |位置| !位置.文件路径.is_empty());
        // 由指令臂自行处理异常的 opcode：位置设置与异常检查仅在慢路径内发射（快路径不抛）。
        let 指令臂处理异常 = 由指令臂处理异常(&指令.操作码);
        if !指令臂处理异常 && (自带位置 || 操作码可抛(&指令.操作码)) {
            self.发射设置异常位置(构建器, 模块)?;
        }

        match 指令.操作码 {
            操作码::加法 => {
                if self.指令可静态整数化(指令) {
                    self.发射静态整数算术(构建器, 模块, 指令, base::堆操作::堆_加法)?;
                } else {
                    self.发射整数算术快慢路径(构建器, 模块, 指令, 数值算术种类::加法)?;
                }
            }
            操作码::减法 => {
                if self.指令可静态整数化(指令) {
                    self.发射静态整数算术(构建器, 模块, 指令, base::堆操作::堆_减法)?;
                } else {
                    self.发射整数算术快慢路径(构建器, 模块, 指令, 数值算术种类::减法)?;
                }
            }
            操作码::乘法 => {
                if self.指令可静态整数化(指令) {
                    self.发射静态整数算术(构建器, 模块, 指令, base::堆操作::堆_乘法)?;
                } else {
                    self.发射整数算术快慢路径(构建器, 模块, 指令, 数值算术种类::乘法)?;
                }
            }
            操作码::除法 => {
                self.发射数值除法快慢路径(构建器, 模块, 指令)?;
            }
            操作码::等于 => {
                // 整数对/小数对原生比较；其余类型（文本/结构体/混合/NaN 之外的深度比较）走慢路径堆_实例相等。
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    cranelift_codegen::ir::condcodes::FloatCC::Equal,
                    base::堆操作::堆_实例相等,
                )?;
            }
            操作码::加载 => {
                let 源已知整数 = self.操作数静态整数(&指令.操作数1);
                // 如果结果是「无」，说明这是调用前的实参推入
                if matches!(指令.结果, 操作数::无) {
                    self.推送实参(构建器, 模块, &指令.操作数1)?;
                } else {
                    // 含字符串：字符串常量 → 运行时文本句柄，否则赋值/输出会得到无效句柄 0（空值）。
                    let (源标签, 源载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
                    self.存储值对(构建器, &指令.结果, 源标签, 源载荷);
                    // ⚡双模式⚡ 变量重定型：加载（变量→临时槽）时把源槽静态类型标志传播到目标临时槽。
                    // 与 store 刷新（操作码::存储）协同：丙 被重定型为 小数 后，每次使用 丙 经 加载
                    // 复制到临时槽，临时槽必须继承 丙 的当前类型，否则算术（取操作数类型与载荷）按默认
                    // 整数 读取 f64 位模式→垃圾值（如 丙-3.5 返回 4.6e18）。解释器无此静态表，仅编译器需要。
                    if let (操作数::局部变量(源索引), 操作数::局部变量(_目标索引)) = (&指令.操作数1, &指令.结果) {
                        if *源索引 < self.当前局部变量表.len() {
                            let 传播类型 = self.当前局部变量表[*源索引].clone();
                            self.记录结果类型(&指令.结果, 传播类型);
                        }
                    }
                }
                if !matches!(指令.结果, 操作数::无) {
                    self.记录局部整数状态(&指令.结果, 源已知整数);
                }
            }
            操作码::存储 => {
                // ⚡双模式⚡: STORE 约定为 操作数1=目标变量, 操作数2=源值, 结果=无。
                // 必须从源(操作数2)读取 (标签,载荷) 并写回目标(操作数1)，
                // 否则变量赋值永远写不进目标（此前导致 a=[] 等赋值结果为空值）。
                let 源操作数 = 指令.操作数2.as_ref().unwrap_or(&指令.操作数1);
                let 源已知整数 = self.操作数静态整数(源操作数);
                let (源标签, 源载荷) = self.取操作数标签与值_含字符串(构建器, 模块, 源操作数)?;
                self.存储值对(构建器, &指令.操作数1, 源标签, 源载荷);
                // ⚡双模式⚡ 变量重定型：store 后把目标局部变量槽的静态类型标志刷新为源值类型，
                // 与算术结果回写（记录结果类型，见 操作数执行器.rs:213）同一机制、同一张表，
                // 使后续 取操作数类型与载荷 取标签与运行时真相一致：
                // 丙=10; 丙/=4 之后 丙 在算术/混合运算中被正确当 小数 处理
                // （解释器无此静态表、直接按真实标签运行时分派，仅编译器需要此刷新）。
                // 仅对简单值（立即数/局部变量）回写；字符串/空值等源不刷新，避免把槽错标为 小数。
                if let 操作数::局部变量(_) = &指令.操作数1 {
                    if matches!(源操作数,
                        操作数::立即整数(_) | 操作数::立即小数(_)
                        | 操作数::立即逻辑(_) | 操作数::局部变量(_)) {
                        let (源是整数, _) = self.取操作数类型与载荷(构建器, 源操作数)?;
                        let 源类型 = if 源是整数 {
                            frontend::底层表示::类型定义::底层表示类型::整数64
                        } else {
                            frontend::底层表示::类型定义::底层表示类型::小数64
                        };
                        self.记录结果类型(&指令.操作数1, 源类型);
                    }
                }
                self.记录局部整数状态(&指令.操作数1, 源已知整数);
            }
            操作码::调用 => {
                if let 操作数::函数引用(索引) = &指令.操作数1 {
                    if *索引 >= frontend::底层表示::模块结构::用户函数索引基址 {
                        // 用户函数调用：参数已是 (标签,载荷) 对
                        if let Some(&函数标识) = self.函数名映射.get(索引) {
                            let 函数返回 = self.函数返回类型.get(索引).cloned()
                                .unwrap_or(frontend::底层表示::类型定义::底层表示类型::空值);
                            if 函数返回 != frontend::底层表示::类型定义::底层表示类型::空值 {
                                // D5 修复：非空返回 = sret 指针。调用方分配 16 字节栈槽并传其地址，
                                // 调用后从栈槽读回 (标签,载荷)。
                                let sret槽 = 构建器.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                                let sret地址 = 构建器.ins().stack_addr(types::I64, sret槽, 0);
                                let mut 调用实参 = vec![sret地址];
                                调用实参.extend_from_slice(&self.当前实参列表);
                                let 调用 = 模块.declare_func_in_func(函数标识, &mut 构建器.func);
                                构建器.ins().call(调用, &调用实参);
                                let 结果标签 = 构建器.ins().load(types::I64, MemFlags::new(), sret地址, 0);
                                let 结果载荷 = 构建器.ins().load(types::I64, MemFlags::new(), sret地址, 8);
                                self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
                            } else {
                                // void 用户函数：与解释器一致，调用结果记为 空值
                                let 调用 = 模块.declare_func_in_func(函数标识, &mut 构建器.func);
                                构建器.ins().call(调用, &self.当前实参列表);
                                let 空值载荷 = 构建器.ins().iconst(types::I64, 0);
                                self.存储值(构建器, &指令.结果, 标签_空值, 空值载荷);
                            }
                            self.当前实参列表.clear();
                        }
                    } else if *索引 == 0 {
                        // ⚡双模式⚡: 输出 经统一 CALL 0 → 运行时 系统调用(0)，
                        // 与解释器同一份实现，支持任意值（整数/小数/逻辑/文本/空值），
                        // 不再仅限堆文本句柄（旧 智语言输出文本 仅认 标签_句柄，导致整型/计算值输出空白）。
                        self.编译系统调用(构建器, 模块, 指令, *索引)?;
                    } else {
                        // ⚡双模式⚡: CALL 1-99 → 运行时 智语言_系统调用
                        self.编译系统调用(构建器, 模块, 指令, *索引)?;
                    }
                    // ⚡双模式⚡: 异常检查改由主循环依 操作码可抛 自动注入（与解释器逐指令检查对称，
                    //   抛出(CALL 120)/通道发送(CALL 67 已关闭)/任务等待(CALL 161 任务内抛) 均被捕获并上抛）。
                }
            }
            操作码::创建结构体 => {
                self.编译堆操作(构建器, 模块, 指令, 36)?;
            }
            操作码::字段加载 => {
                self.编译堆操作(构建器, 模块, 指令, 37)?;
            }
            操作码::字段存储 => {
                self.编译堆操作(构建器, 模块, 指令, 38)?;
            }
            操作码::深度复制 => {
                // ⚡双模式⚡: 传值语义深拷贝，与解释器 一元寄存器指令(堆_深拷贝) 对齐
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_深拷贝 as usize)?;
            }
            操作码::数组加载 => {
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_数组加载 as usize)?;
            }
            // ═══════════════════════════════════════════════════════════════
            // 2026-08-15 统一索引分发：用户 容器[键] 语法唯一编译入口（类型可能未知）
            // ⚡双模式⚡: 运行时按堆实际类型分发（数组→1-based 越界抛异常；映射→值转键缺键抛异常）
            操作码::索引加载 => {
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_索引加载 as usize)?;
            }
            操作码::索引存储 => {
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_索引存储 as usize)?;
            }
            操作码::数组长度 => {
                self.编译堆操作(构建器, 模块, 指令, 9)?;
            }
            // ═══════════════════════════════════════════════════════════════
            // ⚡双模式⚡: 纯计算 opcode — Cranelift 原生指令，无运行时依赖
            // ═══════════════════════════════════════════════════════════════

            // ── 比较运算 ──
            操作码::不等于 => {
                // 整数对/小数对原生 !=；其余走慢路径 堆_实例不等（深度比较否定）。
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                    cranelift_codegen::ir::condcodes::FloatCC::NotEqual,
                    base::堆操作::堆_实例不等,
                )?;
            }
            操作码::小于 => {
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::SignedLessThan,
                    cranelift_codegen::ir::condcodes::FloatCC::LessThan,
                    base::堆操作::堆_小于,
                )?;
            }
            操作码::大于 => {
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThan,
                    cranelift_codegen::ir::condcodes::FloatCC::GreaterThan,
                    base::堆操作::堆_大于,
                )?;
            }
            操作码::小于等于 => {
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::SignedLessThanOrEqual,
                    cranelift_codegen::ir::condcodes::FloatCC::LessThanOrEqual,
                    base::堆操作::堆_小于等于,
                )?;
            }
            操作码::大于等于 => {
                self.发射数值比较快慢路径(
                    构建器,
                    模块,
                    指令,
                    cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThanOrEqual,
                    cranelift_codegen::ir::condcodes::FloatCC::GreaterThanOrEqual,
                    base::堆操作::堆_大于等于,
                )?;
            }

            // ── 位运算 ──
            操作码::位与 => {
                self.发射整数位运算快慢路径(构建器, 模块, 指令, 二元整数位种类::位与, base::堆操作::堆_位与)?;
            }
            操作码::位或 => {
                self.发射整数位运算快慢路径(构建器, 模块, 指令, 二元整数位种类::位或, base::堆操作::堆_位或)?;
            }
            操作码::异或 => {
                self.发射整数位运算快慢路径(构建器, 模块, 指令, 二元整数位种类::异或, base::堆操作::堆_异或)?;
            }
            操作码::位非 => {
                use cranelift_codegen::ir::condcodes::IntCC;
                let (标签, 载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
                let 标签_整数值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                let 是整数 = 构建器.ins().icmp(IntCC::Equal, 标签, 标签_整数值);
                let 快块 = 构建器.create_block();
                let 慢块 = 构建器.create_block();
                let 合并块 = 构建器.create_block();
                构建器.ins().brif(是整数, 快块, &[], 慢块, &[]);
                构建器.switch_to_block(快块);
                let 取反 = 构建器.ins().bnot(载荷);
                self.存储值对(构建器, &指令.结果, 标签_整数值, 取反);
                构建器.ins().jump(合并块, &[]);
                构建器.switch_to_block(慢块);
                self.发射慢路径堆操作(构建器, 模块, 指令, base::堆操作::堆_位非)?;
                构建器.ins().jump(合并块, &[]);
                构建器.switch_to_block(合并块);
            }
            操作码::左移 => {
                self.发射整数位运算快慢路径(构建器, 模块, 指令, 二元整数位种类::左移, base::堆操作::堆_左移)?;
            }
            操作码::右移 => {
                self.发射整数位运算快慢路径(构建器, 模块, 指令, 二元整数位种类::右移, base::堆操作::堆_右移)?;
            }

            // ── 逻辑运算 ──
            操作码::逻辑与 => {
                self.发射逻辑运算原生(构建器, 模块, 指令, false, false)?;
            }
            操作码::逻辑或 => {
                self.发射逻辑运算原生(构建器, 模块, 指令, false, true)?;
            }
            操作码::逻辑非 => {
                self.发射逻辑运算原生(构建器, 模块, 指令, true, false)?;
            }

            // ── 算术扩展 ──
            操作码::整除 => {
                self.发射整数整除快慢路径(构建器, 模块, 指令)?;
            }
            操作码::取余 => {
                self.发射整数取余快慢路径(构建器, 模块, 指令)?;
            }
            操作码::取负 => {
                self.发射取负快慢路径(构建器, 模块, 指令)?;
            }

            // ── 类型转换（真值转换，非仅重打标签）──
            // ⚡双模式⚡ 统一委托 base 堆_整数转小数/堆_小数转整数（带类型守卫：类型不匹配→空值），
            // 消除编译器无条件 fcvt 对非预期类型的硬转（与解释器空值语义分歧）
            操作码::整数转小数 => {
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_整数转小数)?;
                self.记录结果类型(&指令.结果, frontend::底层表示::类型定义::底层表示类型::小数64);
            }
            操作码::小数转整数 => {
                self.编译堆操作(构建器, 模块, 指令, base::堆操作::堆_小数转整数)?;
                self.记录结果类型(&指令.结果, frontend::底层表示::类型定义::底层表示类型::整数64);
            }

            // ═══════════════════════════════════════════════════════════════
            // ⚡双模式⚡: 所有堆/系统级 opcode → 运行时 智语言_堆操作（与解释器同一份算法）
            // 控制流/并发/闭包等后续波次暂以 空值 占位。
            // ═══════════════════════════════════════════════════════════════
            // ── 通道关闭：桥接 CALL 69（运行时已真实实现 并发关闭）──
            操作码::通道关闭 => {
                let (标签, 载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                self.当前实参列表.clear();
                self.当前实参列表.push(标签);
                self.当前实参列表.push(载荷);
                self.编译系统调用(构建器, 模块, 指令, 69)?;
            }
            // ── 任务让出：桥接 CALL 117（运行时已真实实现 任务让出）──
            操作码::任务让出 => {
                self.当前实参列表.clear();
                self.编译系统调用(构建器, 模块, 指令, 117)?;
            }
            // 🆕 方案B S4：设置异常处理/弹出异常处理 opcode 已删除（前端不再发射，注入异常检查静态直跳）。
            // ⚡双模式⚡ 空值检查：与解释器 VM 空值检查语义严格一致——
            // 源值为空值时激活「空值引用」异常并跳 捕获 块；非空则写回源值。
            // 复用已单源的 编译抛出（C ABI 智语言_抛出异常 + 注入异常检查），不写第二份异常实现。
            操作码::空值检查 => {
                let (标签, 载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                let 空值常量 = 构建器.ins().iconst(types::I64, 标签_空值 as i64);
                let 是空值 = 构建器.ins().icmp(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    标签,
                    空值常量,
                );
                let 抛块 = 构建器.create_block();
                let 续块 = 构建器.create_block();
                构建器.ins().brif(是空值, 抛块, &[], 续块, &[]);
                构建器.switch_to_block(抛块);
                self.编译抛出(构建器, 模块, "空值引用", "访问了空值")?;
                构建器.ins().jump(续块, &[]);
                构建器.switch_to_block(续块);
                self.存储值对(构建器, &指令.结果, 标签, 载荷);
            }
            操作码::创建闭包 => {
                // ⚡双模式⚡ 闭包创建：将函数索引 + 捕获数 + 捕获值 打包到运行时堆数组中。
                // 数组布局（0-based）：[func_idx, 捕获数, 捕获0, 捕获1, ...]。
                // 注意：当前实参列表是跨指令累加器，赋值等 RHS 求值后未必清空，
                // 故只取末尾「该闭包捕获数」对作为本闭包捕获，排除历史残留值。
                let 函数索引 = match &指令.操作数1 {
                    操作数::函数引用(索引) => *索引,
                    _ => return Err("创建闭包需要函数引用".to_string()),
                };
                let 整数标签 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                let 函数索引值 = 构建器.ins().iconst(types::I64, 函数索引 as i64);
                let 捕获数 = *self.闭包捕获数映射.get(&函数索引).unwrap_or(&0);
                let 捕获数值 = 构建器.ins().iconst(types::I64, 捕获数 as i64);
                let 总对 = self.当前实参列表.len() / 2;
                let 起始对 = 总对.saturating_sub(捕获数);
                let mut 堆参数 = vec![(整数标签, 函数索引值), (整数标签, 捕获数值)];
                for i in 起始对..总对 {
                    堆参数.push((self.当前实参列表[i*2], self.当前实参列表[i*2 + 1]));
                }
                let (结果标签, 结果载荷) = self.运行时堆单元(
                    构建器, 模块,
                    base::堆操作::堆_创建闭包,
                    堆参数.len(),
                    &堆参数,
                )?;
                self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
                self.当前实参列表.clear();
            }
            // ═══════════════════════════════════════════
            // V6: 并发 opcode — 编译模式 C ABI 桥接
            //     任务等待/批量等待/批量等待超时 已路由 CALL 161/162/163（句柄型，无需闭包）
            //     任务启动 待 Stage 4 闭包 thunk（为每个任务体生成 C ABI 入口）
            // ═══════════════════════════════════════════
            操作码::任务等待 => {
                let (标签, 载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                self.编译任务系统调用(构建器, 模块, 指令, 161, &[(标签, 载荷)])?;
                // ⚡双模式⚡ D2：任务内部抛异常 → 拥有值转运行时值 在此线程重抛，异常检查改由主循环自动注入。
            }
            操作码::批量等待 => {
                let (标签, 载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                self.编译任务系统调用(构建器, 模块, 指令, 162, &[(标签, 载荷)])?;
                // 异常检查由主循环按 操作码可抛 自动注入（与 任务等待/批量等待超时 一致，避免双重注入）。
            }
            操作码::批量等待超时 => {
                let (标签1, 载荷1) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                let (标签2, 载荷2) = self.取操作数标签与值(
                    构建器,
                    指令.操作数2.as_ref().unwrap_or(&操作数::无),
                )?;
                self.编译任务系统调用(构建器, 模块, 指令, 163, &[(标签1, 载荷1), (标签2, 载荷2)])?;
                // 异常检查改由主循环自动注入。
            }
            // 任务启动（编译模式）：支持命名函数体 + 闭包/匿名函数体，经 CALL 160 → 运行时 并发启动任务
            // 命名函数：无参、返回 整数/小数/逻辑/空值。闭包：0捕获+轻量任务参数，dispatch 在 thunk 内部。
            操作码::任务启动 => {
                match &指令.操作数1 {
                    操作数::函数引用(索引) => {
                        // ⚡双模式⚡ G2: 命名函数任务与解释器侧 并发执行器::执行任务启动寄存器
                        // 的「函数指针路径」严格一致——无参运行（忽略 操作数2），
                        // 且返回类型经 thunk 通用打包 智语言_打包结果(标签,载荷,输出指针)
                        // 支持任意值类型（含 文本/数组/映射/结构体 等堆对象），
                        // 故不再限制为 整数/小数/逻辑/空值。
                        let thunk标识 = *self.thunk映射.get(索引)
                            .ok_or_else(|| "任务 thunk 未生成（内部错误）".to_string())?;
                        let thunk引用 = 模块.declare_func_in_func(thunk标识, &mut 构建器.func);
                        let thunk地址 = 构建器.ins().func_addr(types::I64, thunk引用);
                        let 标签值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                        self.编译任务系统调用(构建器, 模块, 指令, 160, &[(标签值, thunk地址)])?;
                    }
                    _ => {
                        // 闭包/匿名函数任务：按参数数查找预生成的闭包 dispatch thunk
                        let 参数数 = if 指令.操作数2.is_some() { 1usize } else { 0 };
                        let 闭包thunk = *self.闭包任务thunk映射.get(&参数数)
                            .ok_or_else(|| "闭包任务 thunk 未在预遍生成（内部错误）".to_string())?;
                        let thunk引用 = 模块.declare_func_in_func(闭包thunk, &mut 构建器.func);
                        let thunk地址 = 构建器.ins().func_addr(types::I64, thunk引用);
                        let (闭包标签, 闭包载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                        let 标签值 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                        // 参数组：[thunk地址, 闭包句柄, 任务参数…] → 运行时参数数组
                        let mut 全部参数 = vec![(标签值, thunk地址), (闭包标签, 闭包载荷)];
                        if let Some(参数) = &指令.操作数2 {
                            let (p标签, p载荷) = self.取操作数标签与值(构建器, 参数)?;
                            全部参数.push((p标签, p载荷));
                        }
                        self.编译任务系统调用(构建器, 模块, 指令, 160, &全部参数)?;
                    }
                }
            }
            操作码::调试位置 | 操作码::调试断点 => {
                // 防御性 no-op：降级层从不发射 操作码::调试位置/调试断点（调试行号/列号信息已随
                // 指令.调试位置 字段在 187-207 行统一注入异常位置，双模异常位置 parity 由此保证），
                // 故该分支实际不可达。保留显式路由避免未来若发射时落入 _ => 兜底报错。
                // ⚠️ 断点式交互调试器（运行期暂停/单步）目前编译模式不支持，属已知增强项，
                // 不影响语义正确性与异常位置对齐。
            }
            // 🆕 方案C2：异常状态单源 opcode（取代 全局变量(0) 伪变量通道）。
            //   三分支均直接调 base::异常运行时 的同一函数——真相源唯一（base 线程局部「待处理」），
            //   彻底消除旧「解释读真值 / 编译读内存格副本」的双载体分歧(X1/X2A 结构性根因)。
            操作码::查询重抛标志 => {
                // 🆕 C2.1：读 base 独立「待重抛」(智语言_异常待重抛) 写入结果寄存器。外部调用有副作用，
                // Cranelift 不常量折叠，故 SSA 化后也安全；不读 base「待处理」以免 finally 期残留污染。
                let 函数 = self.取异常函数(模块, "智语言_异常待重抛")?;
                let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
                let 结果 = 构建器.ins().call(调用, &[]);
                let 标志 = 构建器.func.dfg.first_result(结果);
                self.存储值(构建器, &指令.结果, 标签_整数, 标志);
            }

            操作码::复位重抛标志 => {
                // 🆕 C2.1：复位「待重抛」+ 清「待处理」(保留载荷)：危险块入口 / catch 入口吞异常。
                let 函数 = self.取异常函数(模块, "智语言_复位待重抛")?;
                let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
                构建器.ins().call(调用, &[]);
                let 清函数 = self.取异常函数(模块, "智语言_清除待处理")?;
                let 清调用 = 模块.declare_func_in_func(清函数, &mut 构建器.func);
                构建器.ins().call(清调用, &[]);
            }

            操作码::置位重抛标志 => {
                // 🆕 C2.1：置「待重抛」(须经 finally 外传) + 清「待处理」残留（防 finally 体注入检查误拦）。
                let 函数 = self.取异常函数(模块, "智语言_设置待重抛")?;
                let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
                构建器.ins().call(调用, &[]);
                let 清函数 = self.取异常函数(模块, "智语言_清除待处理")?;
                let 清调用 = 模块.declare_func_in_func(清函数, &mut 构建器.func);
                构建器.ins().call(清调用, &[]);
            }

            操作码::抛出 => {
                // 抛出 异常错误("…")：将异常对象经 系统调用(80) 抛出；异常检查改由主循环自动注入（跳 catch）
                self.当前实参列表.clear();
                self.推送实参(构建器, 模块, &指令.操作数1)?;
                self.编译系统调用(构建器, 模块, 指令, 80)?;
            }
            操作码::传播异常 => {
                // 裸【抛出】重新抛出当前异常：直接调用 C ABI 智语言_重新抛出 置位待处理（不经由
                // 智语言_系统调用(81) 间接调用——否则该调用因无返回值被 Cranelift DCE 优化删除，
                // 导致 始终块 重抛标志被静默吞掉；与 编译抛出 直接调用 智语言_抛出异常 对称）。
                let 函数 = self.取异常函数(模块, "智语言_重新抛出")?;
                let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
                构建器.ins().call(调用, &[]);
                // 异常检查改由主循环自动注入。
            }
            操作码::丢弃 => {
                // 纯寄存器 VM 中 丢弃 为 no-op（解释器字节码发射期即跳过）。
                // 编译模式同样忽略：Cranelift SSA 值不被消费即自然丢弃。
            }
            操作码::取地址 => {
                // ⚡双模式⚡ by-ref：将源 (标签,载荷) 装箱为堆单元，返回 (标签_句柄, 句柄)。
                // 编译模式无 SSA 变量稳定地址，故以堆单元句柄作为「引用」载体。
                let (源标签, 源载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
                let (结果标签, 结果载荷) = self.运行时堆单元(
                    构建器, 模块,
                    base::堆操作::堆_创建引用单元,
                    1,
                    &[(源标签, 源载荷)],
                )?;
                self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
            }
            操作码::间接加载 => {
                // ⚡双模式⚡ by-ref：从堆单元（引用）读取 (标签,载荷)。
                let (ref标签, ref载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
                let (结果标签, 结果载荷) = self.运行时堆单元(
                    构建器, 模块,
                    base::堆操作::堆_引用读取,
                    1,
                    &[(ref标签, ref载荷)],
                )?;
                self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
            }
            操作码::间接存储 => {
                // ⚡双模式⚡ by-ref：将值原地写入堆单元（引用）。
                let (ref标签, ref载荷) = self.取操作数标签与值_含字符串(构建器, 模块, &指令.操作数1)?;
                let 值来源 = 指令.操作数2.as_ref().unwrap_or(&操作数::无);
                let (值标签, 值载荷) = self.取操作数标签与值_含字符串(构建器, 模块, 值来源)?;
                self.运行时堆单元(
                    构建器, 模块,
                    base::堆操作::堆_引用写入,
                    2,
                    &[(ref标签, ref载荷), (值标签, 值载荷)],
                )?;
            }
            操作码::间接调用 => {
                // ⚡双模式⚡ 间接调用闭包 — Cranelift dispatch chain
                // 先保存参数再 clear（确保捕获到的参数完整）
                let 当前参数: Vec<Value> = self.当前实参列表.clone();
                self.当前实参列表.clear();
                let (闭包标签, 闭包载荷) = self.取操作数标签与值(构建器, &指令.操作数1)?;
                // ⚡双模式⚡ 按 操作数标签 运行时判定分支：函数指针 → C1 普通函数 dispatch；
                // 否则（闭包句柄等）→ 闭包 dispatch。不能用全局 闭包索引列表.is_empty() 判定，
                // 否则同模块存在其他闭包会错误地把普通函数指针 indirect call 导向闭包分支。
                let 函数指针标签常量 = 构建器.ins().iconst(types::I64, 标签_函数指针 as i64);
                let 是函数指针 = 构建器.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, 闭包标签, 函数指针标签常量);
                let c1派发块 = 构建器.create_block();
                let 闭包派发块 = 构建器.create_block();
                构建器.ins().brif(是函数指针, c1派发块, &[], 闭包派发块, &[]);
                // ⚠ 不得在此处 seal 当前持有块：该块可能是「稍后处理的 LIR 块」的分支目标
                //（如果 的布局会把条件块排在真分支块之后；间接调用 位于真分支块）。提前 seal 会让
                // 后续条件跳转 的 brif 触发 cranelift-frontend declare_block_predecessor 的
                // !is_sealed 断言 panic。统一交由函数末尾 构建器.seal_all_blocks() 密封。
                // ⚡双模式⚡ C1 与 闭包 两分支共用同一外层合并块，确保控制流正确汇聚
                let 外层合并块 = 构建器.create_block();
                构建器.switch_to_block(c1派发块);
                {
                    // C1 函数一等公民：运行时取出 func_idx（负编码 -(idx)-1 还原），对全部用户函数做 switch dispatch。
                    let 一 = 构建器.ins().iconst(types::I64, 1);
                    let 载荷加一 = 构建器.ins().iadd(闭包载荷, 一);
                    let func_idx值 = 构建器.ins().ineg(载荷加一);

                    // 候选集合：函数名映射中全部用户函数（排除入口函数 启动程序）。
                    // 入口索引必须取真实记录的 入口函数索引：旧实现假定「入口是列表最后一个」，
                    // 而函数按源码顺序排列且其后还会追加匿名函数/模块初始化，
                    // 结果把某个普通函数排除在外 → 经函数变量调用它时静默得到空值（解释模式正常）。
                    // 候选按索引排序，避免 HashMap 迭代顺序导致产物不可复现。
                    let 入口索引 = self.入口函数索引;
                    let mut 候选: Vec<usize> = self.函数名映射.keys().cloned().filter(|&k| Some(k) != 入口索引).collect();
                    候选.sort_unstable();
                    if 候选.is_empty() {
                        let 空值 = 构建器.ins().iconst(types::I64, 0);
                        self.存储值(构建器, &指令.结果, 标签_空值, 空值);
                        构建器.ins().jump(外层合并块, &[]);
                    } else {
                        let 合并块 = 外层合并块;
                        let 错误块 = 构建器.create_block();
                        let mut 匹配块_ids = Vec::new();
                        for _ in 0..候选.len() { 匹配块_ids.push(构建器.create_block()); }
                        let mut 下一比较块_ids = Vec::new();
                        for i in 0..候选.len() {
                            下一比较块_ids.push(if i < 候选.len() - 1 { 构建器.create_block() } else { 错误块 });
                        }
                        for i in 0..候选.len() {
                            let 比较块 = if i == 0 { 构建器.current_block().unwrap() } else { 下一比较块_ids[i-1] };
                            if i == 0 {
                                let 索引常量 = 构建器.ins().iconst(types::I64, 候选[i] as i64);
                                let 相等 = 构建器.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, func_idx值, 索引常量);
                                构建器.ins().brif(相等, 匹配块_ids[i], &[], 下一比较块_ids[i], &[]);
                                构建器.seal_block(比较块);
                            } else {
                                构建器.switch_to_block(比较块);
                                let 索引常量 = 构建器.ins().iconst(types::I64, 候选[i] as i64);
                                let 相等 = 构建器.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, func_idx值, 索引常量);
                                构建器.ins().brif(相等, 匹配块_ids[i], &[], 下一比较块_ids[i], &[]);
                                构建器.seal_block(比较块);
                            }
                            构建器.switch_to_block(匹配块_ids[i]);
                            let 函数标识 = *self.函数名映射.get(&候选[i])
                                .ok_or_else(|| format!("间接调用：未知函数 {}", 候选[i]))?;
                            let 函数返回 = self.函数返回类型.get(&候选[i]).cloned()
                                .unwrap_or(frontend::底层表示::类型定义::底层表示类型::空值);
                            let 有返回值 = 函数返回 != frontend::底层表示::类型定义::底层表示类型::空值;
                            let sret地址: Option<Value> = if 有返回值 {
                                let sret槽 = 构建器.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                                Some(构建器.ins().stack_addr(types::I64, sret槽, 0))
                            } else { None };
                            let mut 调用参数: Vec<Value> = Vec::new();
                            if let Some(addr) = sret地址 { 调用参数.push(addr); }
                            // ⚡双模式⚡ 每个候选函数按其真实参数数取前 N 对 (标签,载荷)，不足补 0；
                            // 避免异构签名函数共用同一 当前参数 造成 调用 参数数不匹配（对齐闭包 dispatch 修复）。
                            let 真实参数数 = self.函数参数数映射.get(&候选[i]).copied().unwrap_or(0);
                            for k in 0..真实参数数 {
                                if 2 * k + 1 < 当前参数.len() {
                                    调用参数.push(当前参数[2 * k]);
                                    调用参数.push(当前参数[2 * k + 1]);
                                } else {
                                    调用参数.push(构建器.ins().iconst(types::I64, 0));
                                    调用参数.push(构建器.ins().iconst(types::I64, 0));
                                }
                            }
                            let 调用 = 模块.declare_func_in_func(函数标识, &mut 构建器.func);
                            构建器.ins().call(调用, &调用参数);
                            if let Some(addr) = sret地址 {
                                let 结果标签 = 构建器.ins().load(types::I64, MemFlags::new(), addr, 0);
                                let 结果载荷 = 构建器.ins().load(types::I64, MemFlags::new(), addr, 8);
                                self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
                            } else {
                                let 空值载荷 = 构建器.ins().iconst(types::I64, 0);
                                self.存储值(构建器, &指令.结果, 标签_空值, 空值载荷);
                            }
                            构建器.ins().jump(合并块, &[]);
                            构建器.seal_block(匹配块_ids[i]);
                        }
                        构建器.switch_to_block(错误块);
                        let 空值 = 构建器.ins().iconst(types::I64, 0);
                        self.存储值(构建器, &指令.结果, 标签_空值, 空值);
                        构建器.ins().jump(合并块, &[]);
                        构建器.seal_block(错误块);
                        构建器.switch_to_block(合并块);
                    }
                }
                构建器.switch_to_block(闭包派发块);
                let 整数标签 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                // 🔁 阶段 10（2026-09-23）**闭包表示统一**：闭包值现为 `堆数据::闭包环境`
                //   （不再是被当作数组的 `[func_idx, 捕获数, 捕获…]`）⇒ 经 base **专用读数入口**
                //   取函数索引：`堆_闭包函数索引(闭包句柄)` ⇒ 返回 `(整数标签, 函数索引)`。
                //   语义与原先"数组下标 0（1-based 索引 1）"**完全等价** ✓
                let (_, func_idx值) = self.运行时堆单元(构建器, 模块,
                    base::堆操作::堆_闭包函数索引, 1,
                    &[(闭包标签, 闭包载荷)])?;

                if self.闭包索引列表.is_empty() {
                    let 空值 = 构建器.ins().iconst(types::I64, 0);
                    self.存储值(构建器, &指令.结果, 标签_空值, 空值);
                    // ⚡双模式⚡ 无闭包时 闭包派发块 仍须有终止指令（跳回合并块），否则 Cranelift
                    // verifier 报「invalid block reference / 块无终止」——合并块在本分支从未被放入布局；
                    // 同时把 current_block 切到 外层合并块，使主循环续发 间接调用 之后的指令（输出/返回）。
                    构建器.ins().jump(外层合并块, &[]);
                    构建器.switch_to_block(外层合并块);
                } else {
                    let 合并块 = 外层合并块;
                    let 错误块 = 构建器.create_block();
                    let n = self.闭包索引列表.len();
                    let mut 匹配块_ids = Vec::new();
                    for _ in 0..n { 匹配块_ids.push(构建器.create_block()); }
                    let mut 下一比较块_ids = Vec::new();
                    for i in 0..n { 
                        下一比较块_ids.push(if i < n - 1 { 构建器.create_block() } else { 错误块 });
                    }
                    // 第一个比较在当前块
                    for i in 0..n {
                        let 比较块 = if i == 0 { 构建器.current_block().unwrap() } else { 下一比较块_ids[i-1] };
                        if i == 0 {
                            let 索引常量 = 构建器.ins().iconst(types::I64, self.闭包索引列表[i] as i64);
                            let 相等 = 构建器.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, func_idx值, 索引常量);
                            构建器.ins().brif(相等, 匹配块_ids[i], &[], 下一比较块_ids[i], &[]);
                            构建器.seal_block(比较块);
                        } else {
                            构建器.switch_to_block(比较块);
                            let 索引常量 = 构建器.ins().iconst(types::I64, self.闭包索引列表[i] as i64);
                            let 相等 = 构建器.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, func_idx值, 索引常量);
                            构建器.ins().brif(相等, 匹配块_ids[i], &[], 下一比较块_ids[i], &[]);
                            构建器.seal_block(比较块);
                        }
                        // 定义匹配块：为每个闭包按其自身捕获数加载捕获值
                        构建器.switch_to_block(匹配块_ids[i]);
                        let 函数标识 = *self.函数名映射.get(&self.闭包索引列表[i])
                            .ok_or_else(|| format!("间接调用：未知闭包函数 {}", self.闭包索引列表[i]))?;
                        // ⚡双模式⚡ 非void闭包返回用 sret 指针传返回值；void闭包（返回类型空值）不传 sret，
                        // 与 函数声明 / 调用 处理器 完全一致，避免 参数数不匹配（如 乘积=甲*乙 返回未推断→非空）。
                        let 闭包返回类型 = self.函数返回类型.get(&self.闭包索引列表[i]).cloned()
                            .unwrap_or(frontend::底层表示::类型定义::底层表示类型::空值);
                        let 有返回值 = 闭包返回类型 != frontend::底层表示::类型定义::底层表示类型::空值;
                        let sret地址: Option<Value> = if 有返回值 {
                            let sret槽 = 构建器.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                            Some(构建器.ins().stack_addr(types::I64, sret槽, 0))
                        } else { None };
                        let mut 调用参数: Vec<Value> = Vec::new();
                        if let Some(addr) = sret地址 { 调用参数.push(addr); }
                        let 该闭包捕获数 = *self.闭包捕获数映射.get(&self.闭包索引列表[i]).unwrap_or(&0);
                        for j in 0..该闭包捕获数 {
                            // 🔁 阶段 10（2026-09-23）：闭包环境按 **0-based** 捕获下标读取
                            //   ⇒ `堆_闭包捕获值(闭包句柄, j)` 直接返回该捕获的 `(标签, 载荷)` 对 ✓
                            //   （原先是对数组按 1-based 偏移 `3 + j` 读 ⇒ 现口径更清晰：0-based ✓）
                            let 下标常量 = 构建器.ins().iconst(types::I64, j as i64);
                            let (c标签, c载荷) = self.运行时堆单元(构建器, 模块,
                                base::堆操作::堆_闭包捕获值, 2,
                                &[(闭包标签, 闭包载荷), (整数标签, 下标常量)])?;
                            调用参数.push(c标签);
                            调用参数.push(c载荷);
                        }
                        // ⚡双模式⚡ 关键修复：每个匹配分支按"该闭包真实参数数"生成实参，而非共用当前调用的 当前参数。
                        // 闭包函数签名 = [捕获..., 参数...]，真实参数数 = 形参列表.len() - 捕获数。
                        // 当前调用的 当前参数 仅含本调用实参的 (标签,载荷) 对；其他闭包分支若参数更多则补 0
                        // （该分支运行时不会被 func_idx 选中，仅满足 Cranelift verifier 静态签名校验），
                        // 若参数更少则只取前 N 对——否则全部闭包共用同一 当前参数 会造成 参数数不匹配
                        // （如 增量(1参)/乘积(2参) 共存：增量调用点给乘积分支只传 1 参，乘积函数声明要 2 参→verifier 报错）。
                        let 闭包索引 = self.闭包索引列表[i];
                        let 真实参数数 = self.闭包参数数映射.get(&闭包索引).copied().unwrap_or(0);
                        for k in 0..真实参数数 {
                            if 2 * k + 1 < 当前参数.len() {
                                调用参数.push(当前参数[2 * k]);
                                调用参数.push(当前参数[2 * k + 1]);
                            } else {
                                // 填充 0：非选中分支运行时不可达，仅满足 verifier 静态签名
                                调用参数.push(构建器.ins().iconst(types::I64, 0));
                                调用参数.push(构建器.ins().iconst(types::I64, 0));
                            }
                        }
                        let 函数引用 = 模块.declare_func_in_func(函数标识, &mut 构建器.func);
                        构建器.ins().call(函数引用, &调用参数);
                        if let Some(addr) = sret地址 {
                            let 结果标签 = 构建器.ins().load(types::I64, MemFlags::new(), addr, 0);
                            let 结果载荷 = 构建器.ins().load(types::I64, MemFlags::new(), addr, 8);
                            self.存储值对(构建器, &指令.结果, 结果标签, 结果载荷);
                        } else {
                            // void 闭包：结果记为 空值（与解释器一致）
                            let 空值载荷 = 构建器.ins().iconst(types::I64, 0);
                            self.存储值(构建器, &指令.结果, 标签_空值, 空值载荷);
                        }
                        构建器.ins().jump(合并块, &[]);
                        构建器.seal_block(匹配块_ids[i]);
                    }
                    // 错误块
                    构建器.switch_to_block(错误块);
                    let 空值 = 构建器.ins().iconst(types::I64, 0);
                    self.存储值(构建器, &指令.结果, 标签_空值, 空值);
                    构建器.ins().jump(合并块, &[]);
                    构建器.seal_block(错误块);
                    // 合并块（外层合并块，统一汇聚）
                    构建器.switch_to_block(合并块);
                }
                // ⚡双模式⚡ 合并块（外层合并块）双分支汇合后统一密封：is_empty 分支已 switch_to_block 放入布局；
                // 非空分支经 合并块=外层合并块 也已放入布局。密封一次即可，避免双密封（seal 已密封块会报错）。
                构建器.seal_block(外层合并块);
            }
            操作码::外部调用 => {
                // 🆕 FFI v1: 外部函数调用 — 通过运行时统一系统调用索引119路由
                // 操作数1 = 函数引用(外部函数索引)，实际参数已由前面的 LOAD(结果:无) 推入 self.当前实参列表
                // 将外部函数索引作为第一个参数推入当前实参列表
                let 函数索引 = match &指令.操作数1 {
                    操作数::函数引用(idx) => *idx,
                    _ => return Err("外部调用：操作数1必须为函数引用".to_string()),
                };
                let 索引标签 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                let 索引值 = 构建器.ins().iconst(types::I64, 函数索引 as i64);
                self.当前实参列表.insert(0, 索引标签);
                self.当前实参列表.insert(1, 索引值);
                self.编译系统调用(构建器, 模块, 指令, 119)?;
                // ⚡双模式⚡ 2026-08-29：宿主 处理外部调用 可能在 FFI 编组/数组长度校验时抛异常
                // （智语言_抛出异常 设线程局部异常标志）。异常检查改由主循环自动注入，
                // 使宿主抛出的 FFI 异常（如数组长度超限）在编译模式能被 捕获 块捕获。
            }
            // 切换（switch）在降级层已翻译为终止指令（条件跳转），不以 opcode 形式出现；
            // 若未来发射，仍走堆操作路由（当前映射未含，保持报错兜底，不静默产出幻影结果）。
            操作码::切换 => {
                if let Some(idx) = self.堆操作索引(&指令.操作码) {
                    self.编译堆操作(构建器, 模块, 指令, idx)?;
                } else {
                    return Err(format!(
                        "编译模式暂不支持操作码【{:?}】；请改用 `运行` 以解释模式执行，或作为缺陷上报",
                        指令.操作码
                    ));
                }
            }
            操作码::通道创建 | 操作码::通道发送 | 操作码::通道接收 => {
                if let Some(idx) = self.堆操作索引(&指令.操作码) {
                    self.编译堆操作(构建器, 模块, 指令, idx)?;
                } else {
                    return Err(format!(
                        "编译模式暂不支持通道操作【{:?}】",
                        指令.操作码
                    ));
                }
            }
            _ => {
                if let Some(idx) = self.堆操作索引(&指令.操作码) {
                    self.编译堆操作(构建器, 模块, 指令, idx)?;
                } else {
                    // ⚡双模式⚡ P0 安全网：任何前端发射但编译器未实现真实处理器的操作码，
                    // 一律编译期报错，禁止静默产出幻影 空值（那会造成隐蔽的双模分歧）。
                    return Err(format!(
                        "编译模式暂不支持的操作码【{:?}】：该操作在编译模式下尚未实现，已拒绝编译（不会静默产出空值）；请改用 `运行` 以解释模式执行，或作为缺陷上报",
                        指令.操作码
                    ));
                }
            }
        }
        // ⚡双模式⚡ 增强1：可抛 opcode 自动注入异常检查（单一真相 = 前端 指令集::操作码可抛）。
        //   替除「各 arm 手插 + 编译堆操作 内部注入」的纪律，新增可抛 opcode 漏插即被 base 契约/双模门禁捕获，
        //   根除 X1/X2A 类「只在编译模式出现」的异常泄漏回归。
        if !指令臂处理异常 && frontend::底层表示::指令集::操作码可抛(&指令.操作码) {
            self.注入异常检查(构建器, 模块)?;
        }
        Ok(())
    }

    /// 🆕 统一帧契约（UFC）2026-09-22：为当前函数建立**影子块**（引用型槽镜像）并压入**编译帧链**，
    /// 同时把**形参槽**的初值镜像进去。
    ///
    /// 引用型槽判定：**非标量**者全部镜像（保守：`文本 / 指针 / 函数指针 / 结构体 / 数组 / 映射 / 枚举 /
    /// 接口型` 均可能承载 `标签_句柄`）⇒ **宁可多镜像，绝不漏根**。
    pub(crate) fn 建立影子帧(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        底层表示函数: &底层表示函数,
    ) -> Result<(), String> {
        self.当前影子块基址 = None;
        self.当前影子槽位映射.clear();
        // ⚠ 2026-09-22 **修正为「全槽镜像」**（原先只镜像「非标量」槽）：
        //   ① **根覆盖正确性（本次修正的真正理由）**：LIR 局部槽的静态类型**无法可靠判定**是否承载句柄
        //      （类型推断保守；`接口/任意` 槽、循环临时槽、经 `加载` 汇入的槽等都可能声明为 `整数64`
        //      却在运行期装 `标签_句柄`）。原过滤使这些槽**没有影子条目** ⇒ 其中的句柄**不是根**
        //      ⇒ 可达性判定偏小（若开启兜底清扫，会**误回收仍被引用的对象**）✗
        //      ⇒ 与解释模式「整帧区间扫描」的根覆盖对齐（宁可多镜像，绝不漏根）。
        //   ② 无副作用：根枚举只认 `标签==句柄`（标量槽永不成为根）；释放清单只含拥有型槽。
        //   ③ ⚠ 已证伪的假设（留档免得重走）：曾以为本过滤也是「编译模式比解释多存活 74 个对象」的
        //      原因（`14接口功能全面验证`：编译 307 / 解释 233）——实测改成全槽镜像后**读数不变**
        //      ⇒ 该 74 差异另有其因（**未定位**，见项目记忆「遗留项」）。
        let 引用型槽: Vec<usize> = (0..底层表示函数.局部变量表.len()).collect();
        if 引用型槽.is_empty() { return Ok(()); }
        let 槽数 = 引用型槽.len();
        let 影子槽 = 构建器.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot, (槽数 * 16) as u32, 3));
        let 基址 = 构建器.ins().stack_addr(types::I64, 影子槽, 0);
        for (对下标, 槽) in 引用型槽.iter().enumerate() { self.当前影子槽位映射.insert(*槽, 对下标); }
        self.当前影子块基址 = Some(基址);
        // 🆕 UFC 释放侧（2026-09-22）：把**拥有型槽**清单经「**影子槽下标**」换算后嵌入产物**数据段**，
        //   随帧一起压入 ⇒ 弹帧时由 base `批量释放影子槽` 使用（门控 `智语言_帧级释放`，
        //   **默认「开」**（2026-09-22 起，两引擎同开同关）；`=0` 为逃生开关退回旧行为）。
        //   为什么用数据段：编译产物是**独立进程**、清单是**编译期已知常量数组** ⇒ 只读常驻、地址稳定。
        //   ⚠ 换算必要性：清单里是**局部槽下标**，而释放读的是**影子块** ⇒ 必须经 当前影子槽位映射 映射；
        //     不在映射中的槽（非引用型槽）不参与释放（本来就无句柄）。
        let 释放清单: Vec<usize> = 底层表示函数
            .拥有型槽索引
            .iter()
            .filter_map(|槽| self.当前影子槽位映射.get(槽).copied())
            .collect();
        let (清单指针, 清单长度) = if 释放清单.is_empty() {
            (构建器.ins().iconst(types::I64, 0), 0usize)
        } else {
            let mut 字节: Vec<u8> = Vec::with_capacity(释放清单.len() * 8);
            for 序 in 释放清单.iter() { 字节.extend_from_slice(&(*序 as u64).to_le_bytes()); }
            let 名 = format!(
                "智语言帧释放清单_{}",
                帧释放清单序号.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let 地址 = self.嵌入字节(模块, 构建器, &字节, &名)?;
            (地址, 释放清单.len())
        };
        // ⚠⚠ 顺序约束（2026-09-22 修正）**必须先压栈、后镜像形参**：
        //   base `智语言_压入编译帧` 会**把影子块整块清零**（消除"栈内存复用带来的残留字节"被当根 /
        //   被误 −1 的隐患，见 base `值类型.rs` 该函数注释）。若先镜像形参再压栈，清零会**抹掉形参镜像**
        //   ⇒ 形参不再是根（可达性偏小）+ 形参拥有型槽释放读 0（既不 −1 也不报错）✗✗
        //   ⇒ 压栈（含清零）必须在任何 `写影子槽` 之前；清零与镜像之间无堆分配 ⇒ 根枚举无空窗风险。
        // 压入编译帧链（base 侧首次压入会自注册本线程根提供者 + 清零影子块）
        let 函数 = self.取异常函数(模块, "智语言_压入编译帧")?;
        let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
        let 槽数值 = 构建器.ins().iconst(types::I64, 槽数 as i64);
        let 长度值 = 构建器.ins().iconst(types::I64, 清单长度 as i64);
        构建器.ins().call(调用, &[基址, 槽数值, 清单指针, 长度值]);
        // 形参槽初值镜像（形参已在入口块 def_var ⇒ 此处 use_var 取值并落影子块）
        for 槽 in 引用型槽.iter().copied() {
            if let Some((标签变量, 载荷变量)) = self.变量映射.get(&槽).copied() {
                let 标 = 构建器.use_var(标签变量);
                let 载 = 构建器.use_var(载荷变量);
                self.写影子槽(构建器, 槽, 标, 载);
            }
        }
        Ok(())
    }

    /// 🆕 统一帧契约（UFC）：弹出编译帧链（**每个返回点都必须调用**；本函数无影子块时为 no-op）。
    pub(crate) fn 弹出影子帧(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
    ) -> Result<(), String> {
        if self.当前影子块基址.is_none() { return Ok(()); }
        let 函数 = self.取异常函数(模块, "智语言_弹出编译帧")?;
        let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
        构建器.ins().call(调用, &[]);
        Ok(())
    }

    /// 🆕 统一帧契约（UFC）：局部槽写入时**同步写影子槽**（仅引用型槽；不在映射中则 no-op）。
    pub(crate) fn 写影子槽(
        &mut self,
        构建器: &mut FunctionBuilder,
        索引: usize,
        标签值: cranelift_codegen::ir::Value,
        载荷值: cranelift_codegen::ir::Value,
    ) {
        let (Some(基址), Some(对下标)) =
            (self.当前影子块基址, self.当前影子槽位映射.get(&索引).copied()) else { return; };
        let 偏移 = 构建器.ins().iconst(types::I64, (对下标 * 16) as i64);
        let 标签地址 = 构建器.ins().iadd(基址, 偏移);
        构建器.ins().store(MemFlags::new(), 标签值, 标签地址, 0);
        let 载荷地址 = 构建器.ins().iadd_imm(标签地址, 8);
        构建器.ins().store(MemFlags::new(), 载荷值, 载荷地址, 0);
    }

    pub(crate) fn 翻译终止指令(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        终止: &终止指令,
    ) -> Result<(), String> {
        // 🆕 方案B S3：静态派发化后不再维护 base 运行时异常处理器栈，catch 终止无需弹栈。
        let 发射catch弹栈 = |_: &mut Self, _: &mut FunctionBuilder, _: &mut ObjectModule| -> Result<(), String> { Ok(()) };
        match 终止 {
            终止指令::返回(Some(值)) => {
                // ⚡双模式⚡ D5 修复：非空返回经 sret 指针写入 (标签,载荷) 后返回 void。
                // 用 含字符串 变体：字符串常量需从数据段解析，否则返回 (0,0)=空值（与解释器不一致，F11/F13 任意返回 text 失败）。
                发射catch弹栈(self, 构建器, 模块)?;
                let (返回标签, 返回载荷) = self.取操作数标签与值_含字符串(构建器, 模块, 值)?;
                if let Some(sret) = self.当前sret指针 {
                    构建器.ins().store(MemFlags::new(), 返回标签, sret, 0);
                    构建器.ins().store(MemFlags::new(), 返回载荷, sret, 8);
                }
                // 🆕 统一帧契约（UFC）：正常返回前**弹出编译帧**（与 prologue 压栈配对）
                self.弹出影子帧(构建器, 模块)?;
                self.编译离开函数帧(构建器, 模块)?;
                构建器.ins().return_(&[]);
            }
            终止指令::返回(None) => {
                // 注：初始化方法内裸 返回 已由降级层 语句转换.rs 统一改写为 返回(Some(自身索引))，
                // 故编译器后端读到的初始化方法返回恒为 返回(Some)，此臂仅服务真正的 void 函数。
                发射catch弹栈(self, 构建器, 模块)?;
                // 🆕 统一帧契约（UFC）：正常返回前**弹出编译帧**（与 prologue 压栈配对）
                self.弹出影子帧(构建器, 模块)?;
                self.编译离开函数帧(构建器, 模块)?;
                构建器.ins().return_(&[]);
            }
            终止指令::无条件跳转(目标) => {
                发射catch弹栈(self, 构建器, 模块)?;
                let Cranelift基本块 = self.基本块映射[目标];
                构建器.ins().jump(Cranelift基本块, &[]);
            }
            终止指令::条件跳转 {
                条件,
                真分支,
                假分支,
            } => {
                // ⚡双模式⚡ 真值判定与解释器 值真值 / base 真值 单一同源：
                //   仅「标签 == 逻辑 或 标签 == 整数」且「载荷 != 0」为真；其余标签（小数/文本/句柄/空值/
                //   未推断类型的运行期值）为假。此前只判 `载荷 != 0`，导致未推断条件（如异构数组元素
                //   运行期为小数或文本）编译判真、解释判假（探针：混合=[1.5,"a"]; 如果 混合[1]）。
                use cranelift_codegen::ir::condcodes::IntCC;
                let (条件标签, 条件载荷) = self.取操作数标签与值_含字符串(构建器, 模块, 条件)?;
                let 逻辑标签 = 构建器.ins().iconst(types::I64, 标签_逻辑 as i64);
                let 整数标签 = 构建器.ins().iconst(types::I64, 标签_整数 as i64);
                let 是逻辑 = 构建器.ins().icmp(IntCC::Equal, 条件标签, 逻辑标签);
                let 是整数 = 构建器.ins().icmp(IntCC::Equal, 条件标签, 整数标签);
                let 是数值标签 = 构建器.ins().bor(是逻辑, 是整数);
                let 非零 = 构建器.ins().icmp_imm(IntCC::NotEqual, 条件载荷, 0);
                let 条件真值 = 构建器.ins().band(是数值标签, 非零);
                let 真块 = self.基本块映射[真分支];
                let 假块 = self.基本块映射[假分支];
                // Cranelift 0.110: brz/brnz→brif
                构建器.ins().brif(条件真值, 真块, &[], 假块, &[]);
            }
            终止指令::切换 { 值, 分支表, 默认分支 } => {
                // ⚡双模式⚡: 编译 切换（此前为 no-op）。按 (分支值, 目标块) 逐个 icmp + 条件跳转，
                // 全部不匹配则跳 默认分支，与解释器 切换 语义一致（比较整数 载荷）。
                let 值v = self.操作数转值(构建器, &值)?;
                let 默认块 = self.基本块映射[默认分支];
                for (分支值, 目标块标识) in 分支表 {
                    let 目标块 = self.基本块映射[目标块标识];
                    let 分支常量 = 构建器.ins().iconst(types::I64, *分支值);
                    let 相等 = 构建器.ins().icmp(
                        cranelift_codegen::ir::condcodes::IntCC::Equal,
                        值v,
                        分支常量,
                    );
                    let 下一块 = 构建器.create_block();
                    构建器.ins().brif(相等, 目标块, &[], 下一块, &[]);
                    构建器.switch_to_block(下一块);
                }
                构建器.ins().jump(默认块, &[]);
            }
        }
        Ok(())
    }

    pub(crate) fn 推送实参(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        操作数: &操作数,
    ) -> Result<(), String> {
        match 操作数 {
            操作数::字符串常量(索引) => {
                // 🔁 阶段 1e（2026-09-23）**修真实缺陷**：此前本分支**直接调 `智语言分配文本自静态`**
                //   （"方案A 静态化"老路径）⇒ 两处后果：
                //     ① **绕过统一字面量表**：该对象不入表 ⇒ **不是根** ⇒ 被对账判为"不可达"
                //        （实测探针 `I_全局根_探针`：表内 `项数=1`，而程序用了 **2** 个字面量，
                //          编译侧 `可达 1` vs 解释侧 `2` ⇒ J2 不可比 ✗）；
                //     ② **每次调用都新建一个 `文本_静态`**（无主）⇒ **字面量作实参**的调用在循环内
                //        **逐次泄漏**（与 1b 修掉的"使用点分配"同类，只是漏在了实参路径 ✗）。
                //   ⇒ 统一改走 `操作数执行器::分配字符串常量句柄`（按 **LIR 常量池索引** 惰性取用；
                //     同一索引 ⇒ 同一对象；并登记入表成为根）✓ 与 `算术执行器`（堆操作实参）**同源** ✓
                let 标签v = 构建器.ins().iconst(types::I64, 标签_句柄 as i64);
                let 载荷v = self.分配字符串常量句柄(构建器, 模块, *索引)?;
                self.当前实参列表.push(标签v);
                self.当前实参列表.push(载荷v);
            }
            操作数::局部变量(_) | 操作数::全局变量(_) => {
                // 全局变量此前落入 `_` 分支被当成 空值 推入实参（如系统调用实参直接是模块级变量时
                // 编译模式收到 空值 ⇒ 与解释模式分歧）。取操作数标签与值 已支持 全局变量 持久区读取。
                let (标签, 载荷) = self.取操作数标签与值(构建器, 操作数)?;
                self.当前实参列表.push(标签);
                self.当前实参列表.push(载荷);
            }
            操作数::立即整数(v) => {
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 标签_整数 as i64));
                self.当前实参列表.push(构建器.ins().iconst(types::I64, *v));
            }
            操作数::立即小数(v) => {
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 标签_小数 as i64));
                self.当前实参列表.push(构建器.ins().iconst(types::I64, v.to_bits() as i64));
            }
            操作数::立即逻辑(v) => {
                let val = if *v { 1i64 } else { 0 };
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 标签_逻辑 as i64));
                self.当前实参列表.push(构建器.ins().iconst(types::I64, val));
            }
            操作数::函数引用(索引) => {
                // 函数引用作为实参：统一发 运行时值::函数指针 负编码（标签_函数指针=6，整数=-(索引)-1）。
                // 适用对象：HTTP 服务端 (CALL 147) 处理器 / FFI 函数指针形参（应用(5, 加倍) 的 加倍）。
                // 2026-08-19 阶段二：HTTP 专用 thunk 替换分支已删除——147 统一经 base 执行后台用户函数
                // 调度，处理器函数索引负编码与解释器一致；编译模式由 回调桥（回调候选播种）承接。
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 标签_函数指针 as i64));
                self.当前实参列表.push(构建器.ins().iconst(types::I64, -(*索引 as i64) - 1));
            }
            _ => {
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 标签_空值 as i64));
                self.当前实参列表.push(构建器.ins().iconst(types::I64, 0));
            }
        }
        Ok(())
    }

    /// 🆕 阶段 3a（2026-09-23）：在**入口函数 prologue** 把「全局变量持久区」注册给 base，
    /// 使其纳入**根枚举**（与解释模式「全局变量表」口径同构；见 `库.rs::枚举编译全局表根`）。
    ///
    /// * `槽数` = 全局数 + 1（前端约定 `全局变量(gi+1)` ⇒ 偏移 0 为**保留空闲槽**）。
    /// * 无全局变量 ⇒ 无数据区（`全局全局值` 为 `None`）⇒ 直接跳过（与 `取全局基址` 的 expect 前提一致）。
    /// * base 侧按 `(基址, 槽数)` 去重 ⇒ 即使多函数调用也幂等 ✓
    fn 发射全局表注册(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        底层表示模块: &底层模块类型,
    ) -> Result<(), String> {
        let 全局数 = 底层表示模块.全局变量列表.len();
        if 全局数 == 0 || self.全局全局值.is_none() {
            return Ok(());
        }
        let 基址 = self.取全局基址(构建器);
        let 槽数 = 构建器.ins().iconst(types::I64, (全局数 + 1) as i64);
        // 声明并调用 智语言_注册编译全局表(基址: i64, 槽数: i64) -> i64（返回值忽略）
        let mut 签名 = Signature::new(CallConv::triple_default(&Triple::host()));
        签名.params.push(AbiParam::new(types::I64));
        签名.params.push(AbiParam::new(types::I64));
        签名.returns.push(AbiParam::new(types::I64));
        let 函数 = 模块
            .declare_function("智语言_注册编译全局表", Linkage::Import, &签名)
            .map_err(|e| format!("声明注册编译全局表函数失败: {}", e))?;
        let 调用 = 模块.declare_func_in_func(函数, &mut 构建器.func);
        构建器.ins().call(调用, &[基址, 槽数]);
        Ok(())
    }

    /// ⚡FFI⚡: 在入口函数 prologue 为每个外部函数发射 智语言_注册外部函数 调用，
    /// 把 FFI 元信息（键/符号/库/返回标签/形参标签）嵌入编译产物数据段并注册到运行时注册表。
    fn 发射外部函数注册(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        底层表示模块: &底层模块类型,
    ) -> Result<(), String> {
        if 底层表示模块.外部函数列表.is_empty() {
            return Ok(());
        }
        // ⚡双模式⚡: 经单翻译器 模块到FFI项 生成与解释模式完全一致的元信息
        let 函数标识 = self.取注册外部函数(模块);
        let 注册函数 = 模块.declare_func_in_func(函数标识, &mut 构建器.func);

        // 🆕 G1：外部结构体布局必须**先于**函数注册写入运行时布局表——
        // shim 元数据构造时凭「精确码 21 + 结构体名」查表还原 #[repr(C)] 布局；
        // 布局缺失会静默退化为不透明指针，结构体参数/返回值随即失效（返回值还会越界崩）。
        let 布局列表 = frontend::降级::公共降级::模块到FFI结构体布局(底层表示模块);
        if !布局列表.is_empty() {
            let 布局函数标识 = self.取注册外部结构体布局(模块);
            let 布局函数 = 模块.declare_func_in_func(布局函数标识, &mut 构建器.func);
            for (序号, 布局) in 布局列表.iter().enumerate() {
                let 名称地址 = self.嵌入字节(模块, 构建器, 布局.名称.as_bytes(), &format!("ffi_结构体名_{}", 序号))?;
                let 名称长值 = 构建器.ins().iconst(types::I64, 布局.名称.len() as i64);
                let 字段地址 = self.嵌入字节(模块, 构建器, &布局.字段类型码, &format!("ffi_结构体字段_{}", 序号))?;
                let 字段长值 = 构建器.ins().iconst(types::I64, 布局.字段类型码.len() as i64);
                let 调用 = 构建器.ins().call(布局函数, &[名称地址, 名称长值, 字段地址, 字段长值]);
                let _ = 构建器.inst_results(调用);
            }
        }

        let ffi项列表 = frontend::降级::公共降级::模块到FFI项(底层表示模块);
        for 项 in &ffi项列表 {
            let 键 = 项.键;
            let 符号地址 = self.嵌入字节(模块, 构建器, 项.c符号.as_bytes(), &format!("ffi_符号_{}", 键))?;
            let 符号长 = 项.c符号.len() as i64;
            let 库地址 = self.嵌入字节(模块, 构建器, 项.库标识.as_bytes(), &format!("ffi_库_{}", 键))?;
            let 库长 = 项.库标识.len() as i64;
            let 形参地址 = self.嵌入字节(模块, 构建器, &项.形参标签, &format!("ffi_形参_{}", 键))?;
            let 形参数 = 项.形参标签.len() as i64;
            let 输出位图字节: Vec<u8> = 项.输出位图.iter().map(|b| if *b { 1u8 } else { 0u8 }).collect();
            let 输出位图地址 = self.嵌入字节(模块, 构建器, &输出位图字节, &format!("ffi_输出位图_{}", 键))?;
            let 输出位图长 = 输出位图字节.len() as i64;
            // 🆕 P3: 嵌入精确 C 类型码（0=缺省），shim 生成时优先使用
            let 形参C类型地址 = self.嵌入字节(模块, 构建器, &项.形参C类型, &format!("ffi_形参C类型_{}", 键))?;
            let 形参C类型长 = 项.形参C类型.len() as i64;
            let 键值 = 构建器.ins().iconst(types::I64, 键 as i64);
            let 返回标签值 = 构建器.ins().iconst(types::I64, 项.返回标签 as i64);
            let 符号长值 = 构建器.ins().iconst(types::I64, 符号长);
            let 库长值 = 构建器.ins().iconst(types::I64, 库长);
            let 形参数值 = 构建器.ins().iconst(types::I64, 形参数);
            let 输出位图长值 = 构建器.ins().iconst(types::I64, 输出位图长);
            let 形参C类型长值 = 构建器.ins().iconst(types::I64, 形参C类型长);
            let 返回C类型值 = 构建器.ins().iconst(types::I64, 项.返回C类型 as i64);
            let 是否静态值 = 构建器.ins().iconst(types::I64, if 项.是否静态 { 1 } else { 0 });
            // 🆕 2026-08-07：原生约定 与 是否静态 是独立维度——原生约定=true 走 shim（真实 C ABI），
            //   静态/动态 由路径扩展名推导。原代码误用 项.是否静态（删 静态 关键字后恒 false）→
            //   exe 注册 FFI 项 原生约定=false → 处理外部调用 走 transmute 回退 → FFI 全返回空值。
            let 原生约定值 = 构建器.ins().iconst(types::I64, if 项.原生约定 { 1 } else { 0 });
            // 🆕 回调：嵌入 函数指针形状（trampoline 形状码，255=非函数指针），
            //   编译模式注册 FFI 项必须携带，否则 处理外部调用 无法替换 trampoline 地址
            //   → C 侧调用负索引地址崩溃（0xC0000005）。
            let 函数指针形状地址 = self.嵌入字节(模块, 构建器, &项.函数指针形状, &format!("ffi_函数指针形状_{}", 键))?;
            let 函数指针形状长 = 项.函数指针形状.len() as i64;
            let 函数指针形状长值 = 构建器.ins().iconst(types::I64, 函数指针形状长);
            let 调用 = 构建器.ins().call(
                注册函数,
                &[键值, 符号地址, 符号长值, 库地址, 库长值, 返回标签值, 形参地址, 形参数值, 输出位图地址, 输出位图长值, 是否静态值, 原生约定值, 形参C类型地址, 形参C类型长值, 返回C类型值, 函数指针形状地址, 函数指针形状长值],
            );
            // 注册函数无返回值，消费结果以满足 Cranelift 校验
            let _ = 构建器.inst_results(调用);

            // 🆕 G1：结构体名走旁路补充（不扩充上面的 17 参签名）。
            // 仅当确有结构体形参/返回值时才发射，避免给无结构体的常见场景加负担。
            let 有结构体 = 项.形参结构体名.iter().any(|n| !n.is_empty())
                || !项.返回结构体名.is_empty();
            if 有结构体 {
                let 名称函数标识 = self.取设置FFI结构体名(模块);
                let 名称函数 = 模块.declare_func_in_func(名称函数标识, &mut 构建器.func);
                // 形参名以 \u{1} 分隔打包为单串，分段数 = 形参个数（非结构体形参为空段）
                let 打包 = 项.形参结构体名.join("\u{1}");
                let 打包地址 = self.嵌入字节(模块, 构建器, 打包.as_bytes(), &format!("ffi_形参结构体名_{}", 键))?;
                let 打包长值 = 构建器.ins().iconst(types::I64, 打包.len() as i64);
                let 返回名地址 = self.嵌入字节(模块, 构建器, 项.返回结构体名.as_bytes(), &format!("ffi_返回结构体名_{}", 键))?;
                let 返回名长值 = 构建器.ins().iconst(types::I64, 项.返回结构体名.len() as i64);
                let 名称调用 = 构建器.ins().call(
                    名称函数,
                    &[键值, 打包地址, 打包长值, 返回名地址, 返回名长值],
                );
                let _ = 构建器.inst_results(名称调用);
            }

            // 🆕 FFI（§6.5.2 第5项）：C 全局变量走旁路标记（不扩充上面的 17 参签名）。
            // 仅当该项确为全局变量时才发射，使 shim 把 `extern "C" { fn 符号() -> T }`
            // 改为 `extern "C" { static 符号: T }` 读取，避免调用变量地址处的机器码（UB）。
            if 项.是否全局变量 {
                let 标记函数标识 = self.取设置FFI全局变量标记(模块);
                let 标记函数 = 模块.declare_func_in_func(标记函数标识, &mut 构建器.func);
                let 标记调用 = 构建器.ins().call(标记函数, &[键值]);
                let _ = 构建器.inst_results(标记调用);
            }

            // 🆕 2026-08-29 FFI 数组：数组元数据走旁路补充（不扩充 17 参签名）。
            // 仅当存在数组形参时才发射。长度索引数组按 u64 逐元素嵌入（usize::MAX 表示无长度参数）。
            let 有数组 = 项.形参数组元素C类型.iter().any(|&码| 码 != 0);
            if 有数组 {
                let 数组函数标识 = self.取设置FFI数组元数据(模块);
                let 数组函数 = 模块.declare_func_in_func(数组函数标识, &mut 构建器.func);
                let 元素码地址 = self.嵌入字节(模块, 构建器, &项.形参数组元素C类型, &format!("ffi_数组元素_{}", 键))?;
                let 元素码长值 = 构建器.ins().iconst(types::I64, 项.形参数组元素C类型.len() as i64);
                let 长度索引字节: Vec<u8> = 项.形参数组长度索引.iter()
                    .flat_map(|&v| (v as u64).to_le_bytes().to_vec()).collect();
                let 长度索引地址 = self.嵌入字节(模块, 构建器, &长度索引字节, &format!("ffi_数组长度_{}", 键))?;
                // 按字节数传入（C ABI 侧 chunks_exact(8) 还原 usize），与 嵌入字节 的 u8 布局一致
                let 长度索引长值 = 构建器.ins().iconst(types::I64, 长度索引字节.len() as i64);
                let 数组调用 = 构建器.ins().call(
                    数组函数,
                    &[键值, 元素码地址, 元素码长值, 长度索引地址, 长度索引长值],
                );
                let _ = 构建器.inst_results(数组调用);
            }
        }
        // 若存在真实 C ABI FFI 函数（原生约定=true，静态/动态均走 shim 统一入口），
        // 注册 shim 分发函数地址（编译模式 exe 启动时 shim 静态库已链接）。
        // 🆕 2026-08-07：是否静态 由 项目依赖.配置 锁路径扩展名推导（语法层恒 false），
        //   不再作为「是否走 shim」的判据——原生约定 才是 shim 路径的唯一判据（静态/动态都经 shim 编组）。
        if ffi项列表.iter().any(|项| 项.原生约定) {
            let 调度签名 = Signature::new(CallConv::triple_default(&Triple::host()));
            let 调度函数标识 = 模块
                .declare_function("z_shim_import_dispatch", Linkage::Import, &调度签名)
                .map_err(|e| format!("声明 z_shim_import_dispatch 失败: {}", e))?;
            let 调度函数 = 模块.declare_func_in_func(调度函数标识, &mut 构建器.func);
            let 调度地址 = 构建器.ins().func_addr(types::I64, 调度函数);
            let 包装注册标识 = self.取注册包装调度函数(模块);
            let 包装注册函数 = 模块.declare_func_in_func(包装注册标识, &mut 构建器.func);
            let 注册调用 = 构建器.ins().call(包装注册函数, &[调度地址]);
            let _ = 构建器.inst_results(注册调用);
        }

        Ok(())
    }

    /// ⚡HTTP/FFI回调⚡: 在入口函数 prologue 注册编译模式用户函数调用器（回调桥 thunk）。
    /// 2026-08-19 阶段二：回调桥不仅承接 FFI 回调，还承接 HTTP 处理器——147 统一经
    /// base 执行后台用户函数 → 用户函数调用器 调度。故独立于 FFI 外部函数注册发射：
    /// 否则无 `外部:` 块的纯 HTTP 程序（外部函数列表为空）会跳过注册 → 处理器空值 → 500。
    /// ① z_shim_register_callback → 外部注册器；② z_shim_set_callback_dispatch ← 系统调用回调；
    /// ③ 回调桥 thunk → 用户函数调用器。仅取函数地址（func_addr）注入 base C ABI，不直接调用。
    fn 发射回调桥注册(
        &mut self,
        构建器: &mut FunctionBuilder,
        模块: &mut ObjectModule,
        有外部函数: bool,
    ) -> Result<(), String> {
        if let Some(桥标识) = self.回调桥函数标识 {
            if 有外部函数 {
                let mut 注册器签名 = Signature::new(CallConv::triple_default(&Triple::host()));
                注册器签名.params.push(AbiParam::new(types::I64));
                // ① 外部注册器（使 注册ffi回调 返回真实 trampoline 地址）
                let 回调注册器标识 = 模块
                    .declare_function("z_shim_register_callback", Linkage::Import, &注册器签名)
                    .map_err(|e| format!("声明 z_shim_register_callback 失败: {}", e))?;
                let 回调注册器 = 模块.declare_func_in_func(回调注册器标识, &mut 构建器.func);
                let 回调注册器地址 = 构建器.ins().func_addr(types::I64, 回调注册器);
                let 注册回调提供者标识 = self.取注册回调提供者(模块);
                let 注册回调提供者函数 = 模块.declare_func_in_func(注册回调提供者标识, &mut 构建器.func);
                let 调用A = 构建器.ins().call(注册回调提供者函数, &[回调注册器地址]);
                let _ = 构建器.inst_results(调用A);

                // ② 回调调度（使 shim trampoline 回调回用户函数）
                let 设置调度标识 = 模块
                    .declare_function("z_shim_set_callback_dispatch", Linkage::Import, &注册器签名)
                    .map_err(|e| format!("声明 z_shim_set_callback_dispatch 失败: {}", e))?;
                let 设置调度函数 = 模块.declare_func_in_func(设置调度标识, &mut 构建器.func);
                let 设置调度地址 = 构建器.ins().func_addr(types::I64, 设置调度函数);
                let 回调调度标识 = self.取设置回调调度(模块);
                let 回调调度函数 = 模块.declare_func_in_func(回调调度标识, &mut 构建器.func);
                let 调用B = 构建器.ins().call(回调调度函数, &[设置调度地址]);
                let _ = 构建器.inst_results(调用B);
            }

            // ③ 回调桥 thunk → 用户函数调用器（承接 执行后台用户函数 的最后一跳；
            //    智语言_注册用户函数调用器 在 base 中恒可用，无需 shim）
            let 桥函数 = 模块.declare_func_in_func(桥标识, &mut 构建器.func);
            let 桥地址 = 构建器.ins().func_addr(types::I64, 桥函数);
            let 注册用户函数标识 = self.取注册用户函数调用器(模块);
            let 注册用户函数函数 = 模块.declare_func_in_func(注册用户函数标识, &mut 构建器.func);
            let 调用C = 构建器.ins().call(注册用户函数函数, &[桥地址]);
            let _ = 构建器.inst_results(调用C);
        }
        Ok(())
    }

    /// ⚡FFI⚡: 将字节序列嵌入编译产物数据段，返回其运行时地址（I64）。
    /// 数据段随可执行文件加载而常驻，运行时 C-ABI 注册函数可安全读取指针内容。
    /// ⚠ 2026-09-28：由 `fn` 提升为 `pub(crate) fn` —— 供 `系统调用执行器.rs` 的
    ///   `编译压入调用帧` 复用（它需把函数名放进数据段再取运行时地址；见该函数注释的 VerifierError 教训）。
    pub(crate) fn 嵌入字节(
        &mut self,
        模块: &mut ObjectModule,
        构建器: &mut FunctionBuilder,
        字节: &[u8],
        名: &str,
    ) -> Result<Value, String> {
        let mut 数据描述 = DataDescription::new();
        // ⚠ 2026-11-03（验证中发现并修复）：**必须声明对齐**，默认对齐是 1。
        //   本函数被多种数据复用，其中两种是**按 usize 读的数组**：
        //     · `智语言帧释放清单_*`（拥有型槽下标，base `帧消亡_释放` 用
        //       `slice::from_raw_parts::<usize>` 读）—— 未对齐 ⇒ 违反该函数的前置条件；
        //     · 其它按机器字读的数据段同理。
        //   多个数据对象在同一个节里**顺序紧凑排布**（前一个若是奇数长度的字符串，后一个就落在
        //   非 8 对齐地址）⇒ 调试版 base（debug_assertions 开启 UB 前置条件检查）会在弹帧时
        //   直接 `unsafe precondition(s) violated` → `thread caused non-unwinding panic. aborting.`
        //   （实测 3/8 自测用例命中，进程 rc=0xC0000409；release 版因检查被编译掉而"看起来正常"，
        //   但仍是未定义行为）。统一按 8 对齐即可覆盖所有当前用途，代价仅几个填充字节。
        数据描述.set_align(8);
        数据描述.define(字节.to_vec().into_boxed_slice());
        let 数据标识 = 模块
            .declare_data(名, Linkage::Local, false, false)
            .map_err(|e| format!("声明 FFI 数据 {} 失败: {}", 名, e))?;
        模块
            .define_data(数据标识, &数据描述)
            .map_err(|e| format!("定义 FFI 数据 {} 失败: {}", 名, e))?;
        let 全局值 = 模块.declare_data_in_func(数据标识, &mut 构建器.func);
        let 地址 = 构建器.ins().global_value(types::I64, 全局值);
        Ok(地址)
    }

}

#[cfg(test)]
mod 由指令臂处理异常契约 {
    use super::{由指令臂处理异常, 操作码, 操作码可抛};

    /// 白名单必须列出自己负责异常的每个 opcode；同时集合必须 ⊆ 操作码可抛，
    /// 否则「指令臂接管」会把本应由公共路径注入的异常检查/位置设置吞掉。
    #[test]
    fn 由指令臂处理异常集合为可抛子集() {
        let 白名单 = vec![
            操作码::加法, 操作码::减法, 操作码::乘法, 操作码::取负,
            操作码::等于, 操作码::不等于,
            操作码::小于, 操作码::大于, 操作码::小于等于, 操作码::大于等于,
            操作码::位与, 操作码::位或, 操作码::异或, 操作码::位非, 操作码::左移, 操作码::右移,
            操作码::逻辑与, 操作码::逻辑或, 操作码::逻辑非,
            操作码::整除, 操作码::取余,
            操作码::除法,
        ];
        for 码 in &白名单 {
            assert!(由指令臂处理异常(码), "白名单清单漏列 {:?}", 码);
            assert!(操作码可抛(码), "白名单含不可抛 opcode {:?}（不是 操作码可抛 子集）", 码);
        }
        // 未在清单内的普通 opcode 不得被白名单接管
        assert!(!由指令臂处理异常(&操作码::幂));
        assert!(!由指令臂处理异常(&操作码::深度复制));
    }
}
