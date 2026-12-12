"""Form questions settled by rule (ADR 0033): no LLM, no new claim."""
import shutil

from jobpipe.config.settings import PolicyCfg
from jobpipe.services import kb as kbmod
from jobpipe.services.derive import derive, names_own_employer

from .conftest import REPO


def kb_(tmp_path):
    shutil.copytree(REPO / "config.example" / "kb", tmp_path / "kb")
    return kbmod.load(tmp_path / "kb")


def test_rules(tmp_path):
    kb, pol = kb_(tmp_path), PolicyCfg()
    emp = sorted(kb.employers())[0]
    assert derive("What gender identity do you most closely identify with?", "combobox",
                  ["Female", "Male", "I don't wish to answer"], kb, pol) == "I don't wish to answer"
    assert derive("Have you ever worked for Figma before?", "combobox", ["Yes", "No"], kb, pol,
                  company="Figma") == "No"
    assert derive(f"Have you ever worked for {emp} before?", "combobox", ["Yes", "No"], kb, pol,
                  company=emp) is None                                   # a real former employer: owner
    assert names_own_employer(f"Have you worked at {emp} before?", kb)
    assert derive("I Acknowledge", "checkbox", [], kb, pol) == "Yes"
    assert derive("Please confirm that the information provided is true and complete.", "combobox",
                  ["Yes", "No"], kb, pol) == "Yes"
    assert derive("Do you reside in any of the following countries: Cuba, Iran, North Korea?", "combobox",
                  ["Yes", "No"], kb, pol) == "No"
    assert derive("Do you have the right to reside and work in the European Union, including UK?", "combobox",
                  ["Yes, both", "No, I have no right"], kb, pol) == "No, I have no right"
    assert derive("Which country are you currently based in?", "combobox",
                  ["United Kingdom", "France", "Other"], kb, pol) in (
        "Other", kb.profile.location.split(",")[-1].strip())
    assert derive("How did you hear about this position?", "radio", ["Friend", "LinkedIn", "Other"], kb, pol,
                  source="linkedin_email") == "LinkedIn"
    assert derive("Do you have experience in Molecular Design?", "combobox", ["Yes", "No"], kb, pol) is None
    pol2 = PolicyCfg(absent_experience="no")
    assert derive("Do you have experience in Molecular Design?", "combobox", ["Yes", "No"], kb, pol2) == "No"
    assert derive("Why do you want to join us?", "textarea", [], kb, pol) is None


def test_sms_and_whatsapp_consent_takes_no(tmp_path):
    kb = kb_(tmp_path)
    assert derive("Phone", "radio", ["Yes - I consent to receiving SMS text messages",
                                     "No - I do not consent to receiving SMS text messages"], kb, PolicyCfg()) \
        == "No - I do not consent to receiving SMS text messages"


def test_privacy_notice_acknowledgement_is_ticked(tmp_path):
    kb = kb_(tmp_path)
    pol = PolicyCfg()
    notice = "Capco Job Candidate Privacy Notice Acknowledgement"
    assert derive(notice, "combobox", ["Acknowledge"], kb, pol) == "Acknowledge"
    assert derive("Accept GDPR Notice", "checkbox", [], kb, pol) == "Yes"
    # not a notice: an offer to accept, or a question about the data, stays with the owner
    assert derive("Do you accept a relocation package?", "combobox", ["Yes", "No"], kb, pol) is None
    assert derive("May we share your data with our partners? See our privacy policy for details.", "radio",
                  ["Yes", "No"], kb, pol) is None
