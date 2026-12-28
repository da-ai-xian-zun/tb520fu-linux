// SPDX-License-Identifier: GPL-2.0-only
/*
 * ASoC driver for Awinic AW88461 (PID 0x2308) Smart PA
 *
 * Uses mainline aw88395_lib for ACF firmware parsing, standard regmap_i2c,
 * hardware attenuation ceiling protection, and native ASoC S3 suspend/resume.
 */

#include <linux/bitfield.h>
#include <linux/bitops.h>
#include <linux/cleanup.h>
#include <linux/delay.h>
#include <linux/firmware.h>
#include <linux/i2c.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/property.h>
#include <linux/regmap.h>
#include <linux/regulator/consumer.h>
#include <linux/workqueue.h>
#include <sound/core.h>
#include <sound/pcm.h>
#include <sound/pcm_params.h>
#include <sound/soc.h>
#include <sound/tlv.h>

#include "aw88395/aw88395_data_type.h"
#include "aw88395/aw88395_device.h"

#define AW88461_ACF_FILE		"aw882xx_acf.bin"
#define AW88461_CHIP_ID			0x2308
#define AW88461_SOFT_RESET_VAL		0x55aa

#define AW88461_ID_REG			0x00
#define AW88461_SYSST_REG		0x01
#define AW88461_SYSINT_REG		0x02
#define AW88461_SYSINTM_REG		0x03
#define AW88461_SYSCTRL_REG		0x04
#define AW88461_SYSCTRL2_REG		0x05
#define AW88461_I2SCTRL2_REG		0x07
#define AW88461_DBGCTRL_REG		0x1f
#define AW88461_NGCTRL3_REG		0x5e
#define AW88461_REG_MAX			0xff

/* SYSST (0x01) bits */
#define AW88461_SYSST_UVLS		BIT(14)
#define AW88461_SYSST_BSTOCS		BIT(11)
#define AW88461_SYSST_BSTS		BIT(9)
#define AW88461_SYSST_SWS		BIT(8)
#define AW88461_SYSST_NOCLKS		BIT(5)
#define AW88461_SYSST_CLKS		BIT(4)
#define AW88461_SYSST_OCDS		BIT(3)
#define AW88461_SYSST_OTHS		BIT(1)
#define AW88461_SYSST_PLLS		BIT(0)

#define AW88461_SYSST_CHECK_MASK	(AW88461_SYSST_UVLS | AW88461_SYSST_BSTOCS | \
					 AW88461_SYSST_BSTS | AW88461_SYSST_SWS | \
					 AW88461_SYSST_NOCLKS | AW88461_SYSST_CLKS | \
					 AW88461_SYSST_OCDS | AW88461_SYSST_OTHS | \
					 AW88461_SYSST_PLLS)
#define AW88461_SYSST_NO_SWS_CHECK	(AW88461_SYSST_BSTS | AW88461_SYSST_CLKS | \
					 AW88461_SYSST_PLLS)
#define AW88461_SYSST_SWS_CHECK		(AW88461_SYSST_BSTS | AW88461_SYSST_SWS | \
					 AW88461_SYSST_CLKS | AW88461_SYSST_PLLS)
#define AW88461_SYSST_IIS_CHECK		(AW88461_SYSST_CLKS | AW88461_SYSST_PLLS)

/* SYSINTM (0x03) */
#define AW88461_SYSINTM_MASK_ALL	0xffff

/* SYSCTRL (0x04) bits */
#define AW88461_SYSCTRL_ULS_HMUTE	BIT(15)
#define AW88461_SYSCTRL_I2STXEN		BIT(13)
#define AW88461_SYSCTRL_HMUTE		BIT(8)
#define AW88461_SYSCTRL_AMPPD		BIT(1)
#define AW88461_SYSCTRL_PWDN		BIT(0)

/* SYSCTRL2 (0x05): [9:0] volume attenuation, -0.0940625 dB/step */
#define AW88461_VOL_MASK		GENMASK(9, 0)
#define AW88461_MUTE_VOL		1023
#define AW88461_DEFAULT_ATTEN		200	/* ~-18.8 dB safe power-on default */

/* I2SCTRL2 (0x07): [7:4] RXR TDM slot, [3:0] RXL TDM slot */
#define AW88461_I2S_RXR_SLOT_MASK	GENMASK(7, 4)
#define AW88461_I2S_RXL_SLOT_MASK	GENMASK(3, 0)
#define AW88461_I2S_RX_SLOT_MASK	(AW88461_I2S_RXR_SLOT_MASK | \
					 AW88461_I2S_RXL_SLOT_MASK)

/* DBGCTRL (0x1f) */
#define AW88461_DBGCTRL_CCO_MUX		BIT(13)	/* 0 = divided, 1 = bypass */

/* NGCTRL3 (0x5e) */
#define AW88461_NGCTRL3_NOISE_GATE_EN	BIT(0)

#define AW88461_READ_CHIPID_RETRIES	5
#define AW88461_SYSST_CHECK_MAX		10
#define AW88461_START_RETRIES		3
#define AW88461_START_DELAY_MS		50

#define AW88461_RATES	(SNDRV_PCM_RATE_8000_48000 | SNDRV_PCM_RATE_96000)
#define AW88461_FORMATS	(SNDRV_PCM_FMTBIT_S16_LE | SNDRV_PCM_FMTBIT_S24_LE | \
			 SNDRV_PCM_FMTBIT_S32_LE)

/*
 * Hardware speaker-protection attenuation floor (register units, -0.094 dB/step).
 * 128 enforces a ~-12.0 dB ceiling even if userspace requests maximum volume.
 */
static unsigned int min_atten_reg = 128;
module_param(min_atten_reg, uint, 0644);
MODULE_PARM_DESC(min_atten_reg,
		 "Minimum hardware attenuation register value (0..1023, default 128 ~ -12 dB)");

enum aw88461_pw_status {
	AW88461_PW_OFF = 0,
	AW88461_PW_ON,
};

struct aw88461 {
	struct aw_device *aw_pa;
	struct aw_container *aw_cfg;
	struct regmap *regmap;
	struct mutex lock;
	struct delayed_work start_work;
	unsigned int ctl_atten;
	unsigned int intmask_val;
	unsigned int rx_mask;
	bool amppd_st;
	bool txen_st;
	bool sw_enable;
	bool pstream;
};

static const struct regmap_config aw88461_regmap_config = {
	.reg_bits = 8,
	.val_bits = 16,
	.max_register = AW88461_REG_MAX,
	.reg_format_endian = REGMAP_ENDIAN_LITTLE,
	.val_format_endian = REGMAP_ENDIAN_BIG,
};

static unsigned int aw88461_clamp_atten(unsigned int atten)
{
	unsigned int floor = min(min_atten_reg, (unsigned int)AW88461_MUTE_VOL);

	if (atten < floor)
		atten = floor;
	if (atten > AW88461_MUTE_VOL)
		atten = AW88461_MUTE_VOL;
	return atten;
}

static void aw88461_dev_set_atten(struct aw88461 *aw, unsigned int atten)
{
	unsigned int reg_val = aw88461_clamp_atten(atten);

	regmap_update_bits(aw->regmap, AW88461_SYSCTRL2_REG,
			   AW88461_VOL_MASK, reg_val);
}

static void aw88461_dev_pwd(struct aw88461 *aw, bool pwd)
{
	regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
			   AW88461_SYSCTRL_PWDN,
			   pwd ? AW88461_SYSCTRL_PWDN : 0);
}

static void aw88461_dev_amppd(struct aw88461 *aw, bool amppd)
{
	regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
			   AW88461_SYSCTRL_AMPPD,
			   amppd ? AW88461_SYSCTRL_AMPPD : 0);
}

static void aw88461_dev_i2s_tx(struct aw88461 *aw, bool enable)
{
	regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
			   AW88461_SYSCTRL_I2STXEN,
			   enable ? AW88461_SYSCTRL_I2STXEN : 0);
}

static void aw88461_dev_uls_hmute(struct aw88461 *aw, bool mute)
{
	regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
			   AW88461_SYSCTRL_ULS_HMUTE,
			   mute ? AW88461_SYSCTRL_ULS_HMUTE : 0);
}

static void aw88461_dev_mute(struct aw88461 *aw, bool mute)
{
	if (mute) {
		aw88461_dev_set_atten(aw, AW88461_MUTE_VOL);
		regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
				   AW88461_SYSCTRL_HMUTE,
				   AW88461_SYSCTRL_HMUTE);
		usleep_range(5000, 5100);
	} else {
		regmap_update_bits(aw->regmap, AW88461_SYSCTRL_REG,
				   AW88461_SYSCTRL_HMUTE, 0);
		aw88461_dev_set_atten(aw, aw->ctl_atten);
	}
}

static void aw88461_clear_int_status(struct aw88461 *aw)
{
	unsigned int val;

	/* Hardware requires two reads to clear latched interrupt status. */
	regmap_read(aw->regmap, AW88461_SYSINT_REG, &val);
	regmap_read(aw->regmap, AW88461_SYSINT_REG, &val);
}

static int aw88461_mode1_pll_check(struct aw88461 *aw)
{
	unsigned int val;
	int i, ret;

	for (i = 0; i < AW88461_SYSST_CHECK_MAX; i++) {
		ret = regmap_read(aw->regmap, AW88461_SYSST_REG, &val);
		if (!ret && (val & AW88461_SYSST_IIS_CHECK) == AW88461_SYSST_IIS_CHECK)
			return 0;
		usleep_range(2000, 2050);
	}

	return -ETIMEDOUT;
}

static int aw88461_check_syspll(struct aw88461 *aw)
{
	unsigned int val;
	int ret;

	ret = aw88461_mode1_pll_check(aw);
	if (!ret)
		return 0;

	/* Fallback mode2: temporarily switch CCO_MUX to divided if currently bypass. */
	ret = regmap_read(aw->regmap, AW88461_DBGCTRL_REG, &val);
	if (ret || !(val & AW88461_DBGCTRL_CCO_MUX))
		return -ETIMEDOUT;

	regmap_update_bits(aw->regmap, AW88461_DBGCTRL_REG,
			   AW88461_DBGCTRL_CCO_MUX, 0);
	ret = aw88461_mode1_pll_check(aw);
	regmap_update_bits(aw->regmap, AW88461_DBGCTRL_REG,
			   AW88461_DBGCTRL_CCO_MUX, AW88461_DBGCTRL_CCO_MUX);
	if (ret)
		return ret;

	return aw88461_mode1_pll_check(aw);
}

static int aw88461_check_sysst(struct aw88461 *aw)
{
	unsigned int ng_val = 0, val = 0, expected;
	int i, ret;

	regmap_read(aw->regmap, AW88461_NGCTRL3_REG, &ng_val);
	if (ng_val & AW88461_NGCTRL3_NOISE_GATE_EN)
		expected = AW88461_SYSST_NO_SWS_CHECK;
	else
		expected = AW88461_SYSST_SWS_CHECK;

	for (i = 0; i < AW88461_SYSST_CHECK_MAX; i++) {
		ret = regmap_read(aw->regmap, AW88461_SYSST_REG, &val);
		if (!ret && ((val & AW88461_SYSST_CHECK_MASK) & expected) == expected)
			return 0;
		usleep_range(2000, 2050);
	}

	dev_err(aw->aw_pa->dev, "sysst check failed: reg=0x%04x expected=0x%04x\n",
		val, expected);
	return -ETIMEDOUT;
}

static int aw88461_dev_reg_update(struct aw88461 *aw,
				  const unsigned char *data, unsigned int len)
{
	struct aw_device *aw_dev = aw->aw_pa;
	const __le16 *reg_data;
	unsigned int pairs, i, read_val;
	int ret = 0;

	if (!data || !len || (len & 0x3)) {
		dev_err(aw_dev->dev, "invalid ACF reg section len=%u\n", len);
		return -EINVAL;
	}

	reg_data = (const __le16 *)data;
	pairs = len / 4;

	for (i = 0; i < pairs; i++) {
		u16 reg_addr = le16_to_cpu(reg_data[i * 2]);
		u16 reg_val = le16_to_cpu(reg_data[i * 2 + 1]);

		if (reg_addr == AW88461_SYSCTRL_REG) {
			aw->amppd_st = !!(reg_val & AW88461_SYSCTRL_AMPPD);
			aw->txen_st = !!(reg_val & AW88461_SYSCTRL_I2STXEN);

			ret = regmap_read(aw->regmap, reg_addr, &read_val);
			if (ret)
				return ret;

			/* Preserve live PWDN/AMPPD/HMUTE state during update. */
			read_val &= AW88461_SYSCTRL_PWDN | AW88461_SYSCTRL_AMPPD |
				    AW88461_SYSCTRL_HMUTE;
			reg_val &= ~(AW88461_SYSCTRL_PWDN | AW88461_SYSCTRL_AMPPD |
				     AW88461_SYSCTRL_HMUTE | AW88461_SYSCTRL_I2STXEN);
			reg_val |= read_val | AW88461_SYSCTRL_ULS_HMUTE;
		} else if (reg_addr == AW88461_SYSCTRL2_REG) {
			/* Keep muted while updating registers; never apply raw 0 dB. */
			reg_val = (reg_val & ~AW88461_VOL_MASK) | AW88461_MUTE_VOL;
		} else if (reg_addr == AW88461_SYSINTM_REG) {
			aw->intmask_val = reg_val;
			reg_val = AW88461_SYSINTM_MASK_ALL;
		}

		ret = regmap_write(aw->regmap, reg_addr, reg_val);
		if (ret) {
			dev_err(aw_dev->dev, "reg write 0x%02x=0x%04x failed (%d)\n",
				reg_addr, reg_val, ret);
			return ret;
		}
	}

	aw88461_dev_set_atten(aw, AW88461_MUTE_VOL);
	return 0;
}

static int aw88461_dev_fw_update(struct aw88461 *aw)
{
	struct aw_device *aw_dev = aw->aw_pa;
	struct aw_prof_desc *prof_desc;
	struct aw_sec_data_desc *sec_desc;
	int ret;

	if (aw_dev->prof_index < 0 || aw_dev->prof_index >= aw_dev->prof_info.count)
		return -EINVAL;

	prof_desc = &aw_dev->prof_info.prof_desc[aw_dev->prof_index];
	sec_desc = prof_desc->sec_desc;

	ret = aw88461_dev_reg_update(aw, sec_desc[AW88395_DATA_TYPE_REG].data,
				     sec_desc[AW88395_DATA_TYPE_REG].len);
	if (ret)
		return ret;

	aw_dev->prof_cur = aw_dev->prof_index;
	return 0;
}

static void aw88461_apply_rx_slots_locked(struct aw88461 *aw)
{
	unsigned int rxl, rxr, rem;

	/*
	 * Stock ACF profiles assign individual TDM RX slots 0..5 for the
	 * vendor 6-channel ADSP speaker-protection graph. When the DAI link
	 * runs in 1- or 2-slot stereo TDM mode (e.g. rx_mask = 0x03), map
	 * RXL to the first active RX slot and RXR to the second active RX slot
	 * while preserving SLOT_NUM and each PA's unique IV-sense TX slot in
	 * bits [15:8]; each PA's ACF CHSEL (LEFT vs RIGHT) then selects its
	 * stereo side so all 6 speakers play without TX bus contention.
	 */
	if (!aw->rx_mask || hweight32(aw->rx_mask) > 2)
		return;

	rxl = __ffs(aw->rx_mask);
	rem = aw->rx_mask & ~BIT(rxl);
	rxr = rem ? __ffs(rem) : rxl;
	if (rxl >= 16 || rxr >= 16)
		return;

	regmap_update_bits(aw->regmap, AW88461_I2SCTRL2_REG,
			   AW88461_I2S_RX_SLOT_MASK,
			   FIELD_PREP(AW88461_I2S_RXR_SLOT_MASK, rxr) |
			   FIELD_PREP(AW88461_I2S_RXL_SLOT_MASK, rxl));
}

static int aw88461_dev_start_locked(struct aw88461 *aw)
{
	struct aw_device *aw_dev = aw->aw_pa;
	int ret;

	if (aw_dev->status == AW88461_PW_ON)
		return 0;

	aw88461_apply_rx_slots_locked(aw);

	aw88461_dev_pwd(aw, false);
	usleep_range(2000, 2100);

	ret = aw88461_check_syspll(aw);
	if (ret) {
		dev_err(aw_dev->dev, "PLL lock failed (%d)\n", ret);
		goto err_pwd;
	}

	aw88461_dev_amppd(aw, false);
	usleep_range(1000, 1100);

	ret = aw88461_check_sysst(aw);
	if (ret)
		goto err_sysst;

	if (aw->txen_st)
		aw88461_dev_i2s_tx(aw, true);
	if (aw->amppd_st)
		aw88461_dev_amppd(aw, true);

	aw88461_dev_uls_hmute(aw, false);
	aw88461_dev_mute(aw, false);
	aw88461_clear_int_status(aw);
	regmap_write(aw->regmap, AW88461_SYSINTM_REG, aw->intmask_val);

	aw_dev->status = AW88461_PW_ON;
	return 0;

err_sysst:
	aw88461_dev_i2s_tx(aw, false);
	aw88461_clear_int_status(aw);
	aw88461_dev_amppd(aw, true);
err_pwd:
	aw88461_dev_pwd(aw, true);
	aw_dev->status = AW88461_PW_OFF;
	return ret;
}

static void aw88461_dev_stop_locked(struct aw88461 *aw)
{
	struct aw_device *aw_dev = aw->aw_pa;

	if (aw_dev->status == AW88461_PW_OFF)
		return;

	aw_dev->status = AW88461_PW_OFF;

	aw88461_clear_int_status(aw);
	regmap_write(aw->regmap, AW88461_SYSINTM_REG, AW88461_SYSINTM_MASK_ALL);
	aw88461_dev_uls_hmute(aw, true);
	aw88461_dev_mute(aw, true);
	aw88461_dev_i2s_tx(aw, false);
	usleep_range(1000, 1100);
	aw88461_dev_amppd(aw, true);
	aw88461_dev_pwd(aw, true);
}

static void aw88461_start_pa_locked(struct aw88461 *aw)
{
	struct aw_device *aw_dev = aw->aw_pa;
	int i, ret = 0;

	if (aw_dev->fw_status != AW88395_DEV_FW_OK ||
	    aw_dev->status == AW88461_PW_ON)
		return;

	for (i = 0; i < AW88461_START_RETRIES; i++) {
		if (aw_dev->prof_cur != aw_dev->prof_index) {
			ret = aw88461_dev_fw_update(aw);
			if (ret)
				continue;
		}
		ret = aw88461_dev_start_locked(aw);
		if (!ret)
			return;
	}

	dev_err(aw_dev->dev, "failed to start PA after %d retries (%d)\n",
		AW88461_START_RETRIES, ret);
}

static void aw88461_start_work_fn(struct work_struct *work)
{
	struct aw88461 *aw = container_of(work, struct aw88461, start_work.work);

	guard(mutex)(&aw->lock);
	if (aw->pstream && aw->sw_enable)
		aw88461_start_pa_locked(aw);
}

/* ---------- DAI ops ---------- */

static int aw88461_mute_stream(struct snd_soc_dai *dai, int mute, int stream)
{
	struct aw88461 *aw = snd_soc_component_get_drvdata(dai->component);

	if (stream != SNDRV_PCM_STREAM_PLAYBACK)
		return 0;

	if (mute) {
		scoped_guard(mutex, &aw->lock)
			aw->pstream = false;
		cancel_delayed_work_sync(&aw->start_work);
		guard(mutex)(&aw->lock);
		aw88461_dev_stop_locked(aw);
		return 0;
	}

	if (snd_power_get_state(dai->component->card->snd_card) != SNDRV_CTL_POWER_D0) {
		/*
		 * soc_resume_deferred() unmutes active DAIs while card power
		 * state is SNDRV_CTL_POWER_D2, before userspace calls
		 * snd_pcm_prepare() to re-enable the TDM bit clock. Defer PA
		 * startup until prepare() runs in D0.
		 */
		return 0;
	}

	guard(mutex)(&aw->lock);
	if (aw->aw_pa->fw_status != AW88395_DEV_FW_OK)
		return 0;

	aw->pstream = true;
	if (aw->sw_enable)
		queue_delayed_work(system_wq, &aw->start_work,
				   msecs_to_jiffies(AW88461_START_DELAY_MS));

	return 0;
}

static int aw88461_set_tdm_slot(struct snd_soc_dai *dai, unsigned int tx_mask,
				unsigned int rx_mask, int slots, int slot_width)
{
	struct aw88461 *aw = snd_soc_component_get_drvdata(dai->component);

	if (slot_width != 16 && slot_width != 24 && slot_width != 32)
		return -EINVAL;
	if (slots < 0 || slots > 16)
		return -EINVAL;

	guard(mutex)(&aw->lock);
	aw->rx_mask = rx_mask;
	return 0;
}

static const struct snd_soc_dai_ops aw88461_dai_ops = {
	.mute_stream = aw88461_mute_stream,
	.set_tdm_slot = aw88461_set_tdm_slot,
};

static struct snd_soc_dai_driver aw88461_dai[] = {
	{
		.name = "aw88461-aif",
		.id = 1,
		.playback = {
			.stream_name = "Speaker_Playback",
			.channels_min = 1,
			.channels_max = 8,
			.rates = AW88461_RATES,
			.formats = AW88461_FORMATS,
		},
		.capture = {
			.stream_name = "Speaker_Capture",
			.channels_min = 1,
			.channels_max = 8,
			.rates = AW88461_RATES,
			.formats = AW88461_FORMATS,
		},
		.ops = &aw88461_dai_ops,
	},
};

/* ---------- Mixer kcontrols ---------- */

static int aw88461_profile_info(struct snd_kcontrol *kcontrol,
				struct snd_ctl_elem_info *uinfo)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);
	struct aw_device *aw_dev = aw->aw_pa;
	int count = aw_dev->prof_info.count;

	uinfo->type = SNDRV_CTL_ELEM_TYPE_ENUMERATED;
	uinfo->count = 1;
	if (count <= 0) {
		uinfo->value.enumerated.items = 0;
		return 0;
	}

	uinfo->value.enumerated.items = count;
	if (uinfo->value.enumerated.item >= count)
		uinfo->value.enumerated.item = count - 1;

	strscpy(uinfo->value.enumerated.name,
		aw_dev->prof_info.prof_name_list[aw_dev->prof_info.prof_desc[uinfo->value.enumerated.item].id],
		sizeof(uinfo->value.enumerated.name));
	return 0;
}

static int aw88461_profile_get(struct snd_kcontrol *kcontrol,
			       struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);

	ucontrol->value.integer.value[0] = aw->aw_pa->prof_index;
	return 0;
}

static int aw88461_profile_set(struct snd_kcontrol *kcontrol,
			       struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);
	struct aw_device *aw_dev = aw->aw_pa;
	int idx = ucontrol->value.integer.value[0];

	if (idx < 0 || idx >= aw_dev->prof_info.count)
		return -EINVAL;

	guard(mutex)(&aw->lock);
	if (aw_dev->prof_index == idx)
		return 0;

	aw_dev->prof_index = idx;
	if (aw_dev->status == AW88461_PW_ON) {
		aw88461_dev_stop_locked(aw);
		aw88461_start_pa_locked(aw);
	}
	return 1;
}

static int aw88461_volume_get(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);

	guard(mutex)(&aw->lock);
	ucontrol->value.integer.value[0] = AW88461_MUTE_VOL - aw->ctl_atten;
	return 0;
}

static int aw88461_volume_set(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);
	long val = ucontrol->value.integer.value[0];
	unsigned int atten;

	if (val < 0 || val > AW88461_MUTE_VOL)
		return -EINVAL;

	atten = aw88461_clamp_atten(AW88461_MUTE_VOL - (unsigned int)val);

	guard(mutex)(&aw->lock);
	if (aw->ctl_atten == atten)
		return 0;

	aw->ctl_atten = atten;
	if (aw->aw_pa->status == AW88461_PW_ON)
		aw88461_dev_set_atten(aw, aw->ctl_atten);
	return 1;
}

static int aw88461_switch_get(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);

	guard(mutex)(&aw->lock);
	ucontrol->value.integer.value[0] = aw->sw_enable ? 1 : 0;
	return 0;
}

static int aw88461_switch_set(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *ucontrol)
{
	struct snd_soc_component *codec = snd_kcontrol_chip(kcontrol);
	struct aw88461 *aw = snd_soc_component_get_drvdata(codec);
	bool enable = !!ucontrol->value.integer.value[0];

	if (!enable)
		cancel_delayed_work_sync(&aw->start_work);

	guard(mutex)(&aw->lock);
	if (aw->sw_enable == enable)
		return 0;

	aw->sw_enable = enable;
	if (!enable) {
		aw88461_dev_stop_locked(aw);
	} else if (aw->pstream && aw->aw_pa->fw_status == AW88395_DEV_FW_OK) {
		queue_delayed_work(system_wq, &aw->start_work,
				   msecs_to_jiffies(AW88461_START_DELAY_MS));
	}
	return 1;
}

/* 10-bit attenuation: 0 = -96.23 dB (mute), 1023 = 0 dB (clamped by min_atten_reg) */
static const DECLARE_TLV_DB_SCALE(aw88461_vol_tlv, -9623, 9, 1);

static const struct snd_kcontrol_new aw88461_controls[] = {
	SOC_SINGLE_EXT_TLV("Playback Volume", AW88461_SYSCTRL2_REG,
			   0, AW88461_MUTE_VOL, 0,
			   aw88461_volume_get, aw88461_volume_set, aw88461_vol_tlv),
	SOC_SINGLE_BOOL_EXT("Playback Switch", 0,
			    aw88461_switch_get, aw88461_switch_set),
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.name = "Profile Set",
		.info = aw88461_profile_info,
		.get = aw88461_profile_get,
		.put = aw88461_profile_set,
	},
};

static const struct snd_soc_dapm_widget aw88461_dapm_widgets[] = {
	SND_SOC_DAPM_AIF_IN("AIF_RX", "Speaker_Playback", 0, SND_SOC_NOPM, 0, 0),
	SND_SOC_DAPM_OUTPUT("DAC Output"),
	SND_SOC_DAPM_AIF_OUT("AIF_TX", "Speaker_Capture", 0, SND_SOC_NOPM, 0, 0),
	SND_SOC_DAPM_INPUT("ADC Input"),
};

static const struct snd_soc_dapm_route aw88461_audio_map[] = {
	{ "DAC Output", NULL, "AIF_RX" },
	{ "AIF_TX", NULL, "ADC Input" },
};

/* ---------- Component lifecycle & S3 PM ---------- */

/* Read and parse the ACF once per device; the profiles live as long as it. */
static int aw88461_load_firmware(struct aw88461 *aw)
{
	const struct firmware *cont __free(firmware) = NULL;
	struct aw_device *aw_dev = aw->aw_pa;
	struct aw_container *aw_cfg;
	const char *fw_name = AW88461_ACF_FILE;
	int ret;

	aw_dev->fw_status = AW88395_DEV_FW_FAILED;
	device_property_read_string(aw_dev->dev, "firmware-name", &fw_name);

	ret = request_firmware(&cont, fw_name, aw_dev->dev);
	if (ret)
		return dev_err_probe(aw_dev->dev, ret,
				     "failed to load %s\n", fw_name);

	aw_cfg = devm_kzalloc(aw_dev->dev,
			      struct_size(aw_cfg, data, cont->size), GFP_KERNEL);
	if (!aw_cfg)
		return -ENOMEM;

	aw_cfg->len = cont->size;
	memcpy(aw_cfg->data, cont->data, cont->size);
	aw->aw_cfg = aw_cfg;

	ret = aw88395_dev_load_acf_check(aw_dev, aw_cfg);
	if (ret) {
		dev_err(aw_dev->dev, "ACF check failed for %s (%d)\n", fw_name, ret);
		return ret;
	}

	ret = aw88395_dev_cfg_load(aw_dev, aw_cfg);
	if (ret) {
		dev_err(aw_dev->dev, "ACF parse failed (%d)\n", ret);
		return ret;
	}

	dev_info(aw_dev->dev, "ch%u loaded %s (%d profiles)\n",
		 aw_dev->channel, fw_name, aw_dev->prof_info.count);
	return 0;
}

/* Bring the PA to a known, powered-down state with profile 0 loaded. */
static int aw88461_init_chip(struct aw88461 *aw)
{
	struct aw_device *aw_dev = aw->aw_pa;
	int ret;

	guard(mutex)(&aw->lock);
	ret = regmap_write(aw->regmap, AW88461_ID_REG, AW88461_SOFT_RESET_VAL);
	if (ret) {
		dev_err(aw_dev->dev, "soft reset failed (%d)\n", ret);
		return ret;
	}
	usleep_range(2000, 2500);

	aw_dev->prof_cur = 0;
	aw_dev->prof_index = 0;
	ret = aw88461_dev_fw_update(aw);
	if (ret)
		return ret;

	/* Force clean powered-down initial state. */
	aw_dev->status = AW88461_PW_ON;
	aw88461_dev_stop_locked(aw);

	return 0;
}

static int aw88461_codec_probe(struct snd_soc_component *component)
{
	struct aw88461 *aw = snd_soc_component_get_drvdata(component);

	return aw88461_init_chip(aw);
}

static void aw88461_codec_remove(struct snd_soc_component *component)
{
	struct aw88461 *aw = snd_soc_component_get_drvdata(component);

	cancel_delayed_work_sync(&aw->start_work);
	guard(mutex)(&aw->lock);
	aw88461_dev_stop_locked(aw);
}

static int aw88461_codec_suspend(struct snd_soc_component *component)
{
	struct aw88461 *aw = snd_soc_component_get_drvdata(component);

	cancel_delayed_work_sync(&aw->start_work);
	guard(mutex)(&aw->lock);
	aw88461_dev_stop_locked(aw);
	return 0;
}

static int aw88461_codec_resume(struct snd_soc_component *component)
{
	/* Stay muted until snd_pcm_prepare() restarts the TDM bit clock. */
	return 0;
}

static const struct snd_soc_component_driver soc_component_dev_aw88461 = {
	.probe = aw88461_codec_probe,
	.remove = aw88461_codec_remove,
	.suspend = aw88461_codec_suspend,
	.resume = aw88461_codec_resume,
	.controls = aw88461_controls,
	.num_controls = ARRAY_SIZE(aw88461_controls),
	.dapm_widgets = aw88461_dapm_widgets,
	.num_dapm_widgets = ARRAY_SIZE(aw88461_dapm_widgets),
	.dapm_routes = aw88461_audio_map,
	.num_dapm_routes = ARRAY_SIZE(aw88461_audio_map),
};

/* ---------- I2C driver ---------- */

static int aw88461_read_chip_id(struct i2c_client *i2c, struct regmap *regmap)
{
	unsigned int chip_id = 0;
	int i, ret = -ENXIO;

	for (i = 0; i < AW88461_READ_CHIPID_RETRIES; i++) {
		ret = regmap_read(regmap, AW88461_ID_REG, &chip_id);
		if (!ret) {
			if (chip_id == AW88461_CHIP_ID)
				return 0;
			dev_err(&i2c->dev, "unexpected chip id 0x%04x\n", chip_id);
			return -ENXIO;
		}
		usleep_range(2000, 2500);
	}

	return dev_err_probe(&i2c->dev, ret, "failed to read chip id\n");
}

static int aw88461_i2c_probe(struct i2c_client *i2c)
{
	struct aw88461 *aw;
	struct aw_device *aw_dev;
	u32 ch = 0;
	int ret;

	if (!i2c_check_functionality(i2c->adapter, I2C_FUNC_I2C))
		return -ENXIO;

	ret = devm_regulator_get_enable_optional(&i2c->dev, "dvdd");
	if (ret && ret != -ENODEV)
		return dev_err_probe(&i2c->dev, ret, "failed to enable dvdd\n");

	aw = devm_kzalloc(&i2c->dev, sizeof(*aw), GFP_KERNEL);
	if (!aw)
		return -ENOMEM;

	aw_dev = devm_kzalloc(&i2c->dev, sizeof(*aw_dev), GFP_KERNEL);
	if (!aw_dev)
		return -ENOMEM;

	mutex_init(&aw->lock);
	INIT_DELAYED_WORK(&aw->start_work, aw88461_start_work_fn);
	aw->ctl_atten = aw88461_clamp_atten(AW88461_DEFAULT_ATTEN);
	aw->intmask_val = AW88461_SYSINTM_MASK_ALL;
	aw->sw_enable = true;

	aw->regmap = devm_regmap_init_i2c(i2c, &aw88461_regmap_config);
	if (IS_ERR(aw->regmap))
		return dev_err_probe(&i2c->dev, PTR_ERR(aw->regmap),
				     "failed to init regmap\n");

	ret = aw88461_read_chip_id(i2c, aw->regmap);
	if (ret)
		return ret;

	of_property_read_u32(i2c->dev.of_node, "awinic,audio-channel", &ch);

	aw_dev->i2c = i2c;
	aw_dev->regmap = aw->regmap;
	aw_dev->dev = &i2c->dev;
	aw_dev->chip_id = AW88461_CHIP_ID;
	aw_dev->channel = ch;
	aw_dev->prof_info.prof_type = AW88395_DEV_NONE_TYPE_ID;
	aw_dev->fw_status = AW88395_DEV_FW_FAILED;
	aw_dev->status = AW88461_PW_OFF;
	aw->aw_pa = aw_dev;

	i2c_set_clientdata(i2c, aw);

	ret = aw88461_load_firmware(aw);
	if (ret)
		return ret;

	return devm_snd_soc_register_component(&i2c->dev,
					       &soc_component_dev_aw88461,
					       aw88461_dai,
					       ARRAY_SIZE(aw88461_dai));
}

static const struct i2c_device_id aw88461_i2c_id[] = {
	{ "aw88461" },
	{ }
};
MODULE_DEVICE_TABLE(i2c, aw88461_i2c_id);

static const struct of_device_id aw88461_of_match[] = {
	{ .compatible = "awinic,aw88461" },
	{ }
};
MODULE_DEVICE_TABLE(of, aw88461_of_match);

static struct i2c_driver aw88461_i2c_driver = {
	.driver = {
		.name = "aw88461",
		.of_match_table = aw88461_of_match,
	},
	.probe = aw88461_i2c_probe,
	.id_table = aw88461_i2c_id,
};
module_i2c_driver(aw88461_i2c_driver);

MODULE_DESCRIPTION("ASoC Awinic AW88461 Smart PA Driver");
MODULE_LICENSE("GPL");
